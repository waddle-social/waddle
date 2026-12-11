//! Companion observations are independent of call admission and live bindings.
//! They never create a room, recording or agent dispatch to check readiness.

use std::future::Future;
use std::pin::Pin;
use std::sync::RwLock;
use std::time::Duration;

use serde::Serialize;

/// A requirement that the SFU's companion probe can observe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Companion {
    Version,
    Recorder,
    Captions,
}

impl Companion {
    pub const ALL: [Self; 3] = [Self::Version, Self::Recorder, Self::Captions];

    const fn index(self) -> usize {
        match self {
            Self::Version => 0,
            Self::Recorder => 1,
            Self::Captions => 2,
        }
    }
}

/// The configured LiveKit agent worker name (until #1524 defines it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptionWorkerName(String);

impl CaptionWorkerName {
    pub fn new(name: &str) -> Option<Self> {
        let name = name.trim();
        (!name.is_empty()).then(|| Self(name.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CompanionState {
    Ready,
    Missing,
    Failing,
}

/// The reason is fixed, human-readable text, never a remote response or secret.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct CompanionStatus {
    pub state: CompanionState,
    pub reason: &'static str,
}

impl CompanionStatus {
    pub const fn ready(reason: &'static str) -> Self {
        Self {
            state: CompanionState::Ready,
            reason,
        }
    }

    pub const fn missing(reason: &'static str) -> Self {
        Self {
            state: CompanionState::Missing,
            reason,
        }
    }

    pub const fn failing(reason: &'static str) -> Self {
        Self {
            state: CompanionState::Failing,
            reason,
        }
    }
}

pub type CompanionProbeFuture<'a> = Pin<Box<dyn Future<Output = CompanionStatus> + Send + 'a>>;

/// Read-only LiveKit API seam. A failed request must return Failing, not Missing.
/// The caller enforces a deadline on every request.
pub trait CompanionProbeApi: Send + Sync {
    fn probe<'a>(
        &'a self,
        sfu: &'a crate::TenantSfu,
        companion: Companion,
        worker: Option<&'a CaptionWorkerName>,
    ) -> CompanionProbeFuture<'a>;
}

/// LiveKit v1.13.11 has no non-mutating public API for these requirements.
/// The source evidence and supported version contract are in
/// docs/operations/tenant-calls.md. In particular a successful ListEgress
/// only reads the store; it does not contact an Egress worker.
pub struct LiveKitCompanionApi;

impl CompanionProbeApi for LiveKitCompanionApi {
    fn probe<'a>(
        &'a self,
        _sfu: &'a crate::TenantSfu,
        companion: Companion,
        worker: Option<&'a CaptionWorkerName>,
    ) -> CompanionProbeFuture<'a> {
        Box::pin(async move {
            CompanionStatus::missing(match companion {
                Companion::Version => "LiveKit does not expose a read-only server version API",
                Companion::Recorder => {
                    "LiveKit does not expose recorder worker readiness through the SFU API"
                }
                Companion::Captions if worker.is_none() => "caption worker name is not configured",
                Companion::Captions => {
                    "LiveKit does not expose registered agent workers through the public API"
                }
            })
        })
    }
}

/// One complete observation of one SFU.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct CompanionResults {
    version: CompanionStatus,
    recorder: CompanionStatus,
    captions: CompanionStatus,
}

impl Default for CompanionResults {
    fn default() -> Self {
        let pending = CompanionStatus::missing("probe has not run yet");
        Self {
            version: pending,
            recorder: pending,
            captions: pending,
        }
    }
}

impl CompanionResults {
    pub const fn status(&self, companion: Companion) -> CompanionStatus {
        match companion {
            Companion::Version => self.version,
            Companion::Recorder => self.recorder,
            Companion::Captions => self.captions,
        }
    }
}

/// Readiness history belongs to this SFU instance, not to a tenant's next SFU.
/// Durable history for deadline enforcement is a separate task (#3331).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CompanionSnapshot {
    pub results: CompanionResults,
    ever_ready: [bool; 3],
}

impl CompanionSnapshot {
    pub fn status(&self, companion: Companion) -> CompanionStatus {
        self.results.status(companion)
    }

    pub fn regressed(&self, companion: Companion) -> bool {
        self.ever_ready[companion.index()] && self.status(companion).state != CompanionState::Ready
    }
}

/// The last complete probe pass, shared by all handles of the SFU.
#[derive(Default)]
pub struct CompanionProbes(RwLock<CompanionSnapshot>);

impl CompanionProbes {
    /// Collect without publishing, so a caller can discard stale results after
    /// a manifest or credential change. No lock is held across a request.
    pub async fn collect(
        api: &dyn CompanionProbeApi,
        sfu: &crate::TenantSfu,
        worker: Option<&CaptionWorkerName>,
        timeout: Duration,
    ) -> CompanionResults {
        let probe = |companion| async move {
            tokio::time::timeout(timeout, api.probe(sfu, companion, worker))
                .await
                .unwrap_or(CompanionStatus::failing("probe timed out"))
        };
        let (version, recorder, captions) = tokio::join!(
            probe(Companion::Version),
            probe(Companion::Recorder),
            probe(Companion::Captions),
        );
        CompanionResults {
            version,
            recorder,
            captions,
        }
    }

    pub fn publish(&self, results: CompanionResults) {
        let mut snapshot = self
            .0
            .write()
            .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
        for companion in Companion::ALL {
            snapshot.ever_ready[companion.index()] |=
                results.status(companion).state == CompanionState::Ready;
        }
        snapshot.results = results;
    }

    pub fn snapshot(&self) -> CompanionSnapshot {
        *self
            .0
            .read()
            .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison)
    }

    pub fn ready(&self, companion: Companion) -> bool {
        self.snapshot().status(companion).state == CompanionState::Ready
    }
}
