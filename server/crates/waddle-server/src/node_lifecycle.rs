//! Node lifecycle and socket admission.
//!
//! One authority decides whether this process may admit client sockets and
//! report ready. Readiness, the WebSocket upgrade gate and critical-service
//! failure all read the same state.

use std::sync::atomic::{AtomicBool, Ordering};
use tokio_util::sync::CancellationToken;

/// Critical local services whose unexpected death makes actor ownership and
/// socket admission unsafe in every runtime mode. These are typed operational
/// causes, not XMPP payloads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CriticalNodeFailure {
    RoomRegistryTerminated,
    UserRegistryTerminated,
    WebSocketOwnerPanicked,
    /// A binding was handed to another connection on this node while the
    /// pumps of its old socket were not seen to stop within the transfer
    /// deadline, so the old socket could still be written.
    WebSocketPumpUnjoined,
}

/// The single authority for client admission on this node.
///
/// A physical WebSocket remains local, but it may be admitted only while the
/// node can safely own the logical work behind it. Keeping readiness and the
/// upgrade gate on this same state prevents a fenced node from becoming
/// `/ready`-healthy while still accepting a new socket.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NodeAdmission {
    Starting,
    Serving,
    Draining,
    FencedRecovering,
    Failed(CriticalNodeFailure),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct NodeAdmissionGeneration(u64);

impl NodeAdmissionGeneration {
    fn next(self) -> Self {
        Self(self.0.wrapping_add(1))
    }
}

#[derive(Clone, Debug)]
struct NodeLifecycleState {
    admission: NodeAdmission,
    generation: NodeAdmissionGeneration,
    generation_revoked: CancellationToken,
    /// Latched when startup database-lineage attestation fails (#1652).
    /// While set, no path may promote this node to `Serving` — including
    /// clustering lease recovery's unconditional `serve()` — because the
    /// process may be pointed at a database that is not this deployment's.
    /// The latch is permanent for the process lifetime; recovery is an
    /// operator-driven restart after the lineage cause is fixed.
    startup_blocked: bool,
}

/// A successful admission decision for one socket upgrade, bound to the
/// exact serving generation that issued it. Any lifecycle transition revokes
/// the permit, including a fence followed by recovery back to `Serving`.
#[derive(Clone, Debug)]
pub struct NodeAdmissionPermit {
    state: std::sync::Arc<std::sync::RwLock<NodeLifecycleState>>,
    generation: NodeAdmissionGeneration,
    generation_revoked: CancellationToken,
    fatal_fence: CancellationToken,
    websocket_owner_panicked: std::sync::Arc<AtomicBool>,
    // The WebSocket legacy path binds its permit to the identity revision
    // captured at upgrade. Other admission users need only the node lifecycle.
    identity: Option<(
        waddle_xmpp::ownership::SharedNodeIdentity,
        waddle_xmpp::ownership::NodeIdentityStamp,
    )>,
}

impl NodeAdmissionPermit {
    /// Revalidate at the last safe pre-upgrade boundary. This deliberately
    /// takes only a short read lock: fencing/readiness transitions must never
    /// wait for an HTTP/WebSocket handshake.
    pub fn revalidate(&self) -> Result<(), NodeAdmissionError> {
        self.with_current(|| ())
    }

    /// Validate this exact serving generation and any bound identity revision
    /// while performing one synchronous sink enqueue under read guards. This closes the
    /// gap between a successful validation and `Sink::start_send`: a
    /// lifecycle writer either completes first and rejects the enqueue, or
    /// waits until the enqueue has returned.
    ///
    /// The closure is intentionally short and synchronous: it may check local
    /// transport authority and call `Sink::start_send`, but must not await,
    /// re-enter either authority, or acquire actor/effect-owner locks. The guards
    /// are dropped as soon as that call returns; a later flush may
    /// still reach the underlying WebSocket after revocation as already-
    /// authorized in-flight work. A fatal signal can arrive after the final
    /// check; work that passed that check is already admitted and may finish.
    pub(crate) fn start_send_if_current<E>(
        &self,
        start_send: impl FnOnce() -> Result<(), E>,
    ) -> Result<Result<(), E>, NodeAdmissionError> {
        self.with_current(start_send)
    }

    /// Clone this lifecycle permit with one exact source revision. The source
    /// lock precedes the lifecycle lock at the synchronous enqueue boundary.
    pub(crate) fn with_identity(
        &self,
        source: waddle_xmpp::ownership::SharedNodeIdentity,
        stamp: waddle_xmpp::ownership::NodeIdentityStamp,
    ) -> Self {
        let mut permit = self.clone();
        permit.identity = Some((source, stamp));
        permit
    }

    /// Run a short synchronous local effect under this exact serving
    /// generation and, when bound, the source revision. The closure must not
    /// await, re-enter either authority, or acquire actor/effect-owner locks.
    pub(crate) fn with_current<R>(
        &self,
        effect: impl FnOnce() -> R,
    ) -> Result<R, NodeAdmissionError> {
        if self.websocket_owner_panicked.load(Ordering::Acquire) || self.fatal_fence.is_cancelled()
        {
            return Err(NodeAdmissionError::Revoked);
        }
        match &self.identity {
            Some((source, stamp)) => source
                .with_current_stamp(stamp, |_| self.with_current_generation(effect))
                .ok_or(NodeAdmissionError::Revoked)?,
            None => self.with_current_generation(effect),
        }
    }

    fn with_current_generation<R>(
        &self,
        effect: impl FnOnce() -> R,
    ) -> Result<R, NodeAdmissionError> {
        let state = self
            .state
            .read()
            .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
        if self.websocket_owner_panicked.load(Ordering::Acquire) || self.fatal_fence.is_cancelled()
        {
            return Err(NodeAdmissionError::Revoked);
        }
        if !matches!(state.admission, NodeAdmission::Serving) {
            return Err(NodeAdmissionError::NotServing(state.admission.clone()));
        }
        if state.generation != self.generation {
            return Err(NodeAdmissionError::Revoked);
        }

        let result = effect();
        drop(state);
        Ok(result)
    }

    /// Resolve when the serving generation, fatal fence, or bound identity
    /// revision is revoked. No revoked permit becomes current again.
    pub async fn revoked(&self) {
        match &self.identity {
            Some((_, stamp)) => tokio::select! {
                _ = self.generation_revoked.cancelled() => {}
                _ = self.fatal_fence.cancelled() => {}
                _ = stamp.revoked() => {}
            },
            None => tokio::select! {
                _ = self.generation_revoked.cancelled() => {}
                _ = self.fatal_fence.cancelled() => {}
            },
        }
    }
}

/// Why an HTTP/XMPP connection was not admitted.
#[derive(Clone, Debug, thiserror::Error, PartialEq, Eq)]
pub enum NodeAdmissionError {
    #[error("node is not accepting connections: {0:?}")]
    NotServing(NodeAdmission),
    #[error(
        "node admission permit's serving generation, fatal fence, or identity revision was revoked"
    )]
    Revoked,
}

/// Result of the one startup-only promotion attempted after every critical
/// registry supervisor is armed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StartupServingTransition {
    Promoted,
    AlreadyServing,
    Blocked(NodeAdmission),
}

/// Cloneable lifecycle state shared by readiness and socket admission.
/// `fatal_fence` carries the terminal critical-failure state; it is
/// represented here rather than by a separate readiness boolean.
#[derive(Clone)]
pub struct NodeLifecycle {
    state: std::sync::Arc<std::sync::RwLock<NodeLifecycleState>>,
    fatal_fence: CancellationToken,
    /// Set before signalling a WebSocket-owner panic. This permanent local
    /// cause remains observable while a lifecycle writer waits for readers.
    websocket_owner_panicked: std::sync::Arc<AtomicBool>,
}

impl NodeLifecycle {
    /// Existing single-node/test callers start in their historical serving
    /// state. Production startup uses [`Self::starting`] until all critical
    /// services and routes are constructed.
    pub fn new() -> Self {
        Self::with_admission(NodeAdmission::Serving)
    }

    pub fn starting() -> Self {
        Self::with_admission(NodeAdmission::Starting)
    }

    fn with_admission(admission: NodeAdmission) -> Self {
        Self {
            state: std::sync::Arc::new(std::sync::RwLock::new(NodeLifecycleState {
                admission,
                generation: NodeAdmissionGeneration(0),
                generation_revoked: CancellationToken::new(),
                startup_blocked: false,
            })),
            fatal_fence: CancellationToken::new(),
            websocket_owner_panicked: std::sync::Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn admission(&self) -> NodeAdmission {
        if let Some(failure) = self.pending_websocket_owner_failure() {
            return NodeAdmission::Failed(failure);
        }
        let admission = self
            .state
            .read()
            .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison)
            .admission
            .clone();
        self.pending_websocket_owner_failure()
            .map_or(admission, NodeAdmission::Failed)
    }

    pub fn admit(&self) -> Result<NodeAdmissionPermit, NodeAdmissionError> {
        if self.websocket_owner_panicked.load(Ordering::Acquire) || self.fatal_fence.is_cancelled()
        {
            return Err(NodeAdmissionError::Revoked);
        }
        let state = self
            .state
            .read()
            .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
        if self.websocket_owner_panicked.load(Ordering::Acquire) || self.fatal_fence.is_cancelled()
        {
            return Err(NodeAdmissionError::Revoked);
        }
        match state.admission {
            NodeAdmission::Serving => Ok(NodeAdmissionPermit {
                state: std::sync::Arc::clone(&self.state),
                generation: state.generation,
                generation_revoked: state.generation_revoked.clone(),
                fatal_fence: self.fatal_fence.clone(),
                websocket_owner_panicked: std::sync::Arc::clone(&self.websocket_owner_panicked),
                identity: None,
            }),
            _ => Err(NodeAdmissionError::NotServing(state.admission.clone())),
        }
    }

    pub fn is_ready(&self) -> bool {
        if self.websocket_owner_panicked.load(Ordering::Acquire) || self.fatal_fence.is_cancelled()
        {
            return false;
        }
        let serving = matches!(self.admission(), NodeAdmission::Serving);
        serving
            && !self.websocket_owner_panicked.load(Ordering::Acquire)
            && !self.fatal_fence.is_cancelled()
    }

    pub fn serve(&self) {
        self.transition_nonterminal(NodeAdmission::Serving);
    }

    /// Permanently refuse every future `Serving` promotion for this process.
    /// Called when startup lineage attestation fails; see the field doc on
    /// [`NodeLifecycleState::startup_blocked`].
    ///
    /// Clustering starts before the attestation gate, so a lease-recovery
    /// `serve()` can win the race and promote first. The latch therefore
    /// also DEMOTES an already-`Serving` node back to `Starting` (revoking
    /// the serving generation, which closes any just-admitted sockets) —
    /// otherwise a boolean set after the fact would leave `/ws` open
    /// against the unattested database.
    pub fn latch_startup_block(&self) {
        let mut state = self
            .state
            .write()
            .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
        state.startup_blocked = true;
        if state.admission == NodeAdmission::Serving {
            tracing::warn!(
                "demoting Serving node to Starting: startup lineage attestation failed after a racing promotion"
            );
            state.generation_revoked.cancel();
            state.admission = NodeAdmission::Starting;
            state.generation = state.generation.next();
            state.generation_revoked = CancellationToken::new();
        }
    }

    pub fn startup_blocked(&self) -> bool {
        self.state
            .read()
            .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison)
            .startup_blocked
    }

    /// Complete startup only if no fence/drain/failure won the race while
    /// the HTTP graph was being constructed. Recovery is intentionally a
    /// separate explicit [`Self::serve`] call after the node re-registers.
    pub fn finish_startup(&self) -> StartupServingTransition {
        let mut state = self
            .state
            .write()
            .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
        if self.websocket_owner_panicked.load(Ordering::Acquire) {
            return StartupServingTransition::Blocked(NodeAdmission::Failed(
                CriticalNodeFailure::WebSocketOwnerPanicked,
            ));
        }
        if self.fatal_fence.is_cancelled() {
            return StartupServingTransition::Blocked(state.admission.clone());
        }
        if state.startup_blocked {
            return StartupServingTransition::Blocked(state.admission.clone());
        }
        match state.admission {
            NodeAdmission::Starting => {
                state.generation_revoked.cancel();
                state.admission = NodeAdmission::Serving;
                state.generation = state.generation.next();
                state.generation_revoked = CancellationToken::new();
                StartupServingTransition::Promoted
            }
            NodeAdmission::Serving => StartupServingTransition::AlreadyServing,
            _ => StartupServingTransition::Blocked(state.admission.clone()),
        }
    }

    pub fn begin_drain(&self) {
        self.transition_nonterminal(NodeAdmission::Draining);
    }

    pub fn begin_fenced_recovery(&self) {
        self.transition_nonterminal(NodeAdmission::FencedRecovering);
    }

    pub fn fail(&self, failure: CriticalNodeFailure) {
        let mut state = self
            .state
            .write()
            .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
        let next = NodeAdmission::Failed(failure);
        if state.admission != next {
            state.generation_revoked.cancel();
            state.admission = next;
            state.generation = state.generation.next();
            state.generation_revoked = CancellationToken::new();
        }
        drop(state);
        self.fatal_fence.cancel();
    }

    pub fn critical_failure(&self) -> Option<CriticalNodeFailure> {
        if let Some(failure) = self.pending_websocket_owner_failure() {
            return Some(failure);
        }
        let admission = self.admission();
        if let Some(failure) = self.pending_websocket_owner_failure() {
            return Some(failure);
        }
        match admission {
            NodeAdmission::Failed(failure) => Some(failure),
            _ => None,
        }
    }

    pub(crate) fn note_websocket_owner_panic(&self) {
        self.websocket_owner_panicked.store(true, Ordering::Release);
    }

    /// A panic takes precedence over an earlier or later lifecycle cause so
    /// it remains observable even while the lifecycle writer is blocked.
    pub(crate) fn pending_websocket_owner_failure(&self) -> Option<CriticalNodeFailure> {
        self.websocket_owner_panicked
            .load(Ordering::Acquire)
            .then_some(CriticalNodeFailure::WebSocketOwnerPanicked)
    }

    fn transition_nonterminal(&self, next: NodeAdmission) {
        let mut state = self
            .state
            .write()
            .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
        if (state.startup_blocked
            || self.websocket_owner_panicked.load(Ordering::Acquire)
            || self.fatal_fence.is_cancelled())
            && next == NodeAdmission::Serving
        {
            tracing::warn!(
                current = ?state.admission,
                startup_blocked = state.startup_blocked,
                fatal_fence = self.fatal_fence.is_cancelled(),
                "refusing Serving promotion: startup or fatal failure is latched"
            );
            return;
        }
        if !matches!(state.admission, NodeAdmission::Failed(_)) && state.admission != next {
            state.generation_revoked.cancel();
            state.admission = next;
            state.generation = state.generation.next();
            state.generation_revoked = CancellationToken::new();
        }
    }

    pub(crate) fn fatal_fence_token(&self) -> CancellationToken {
        self.fatal_fence.clone()
    }
}

impl Default for NodeLifecycle {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod readiness_tests;
