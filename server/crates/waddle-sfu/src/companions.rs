//! Companion observations are independent of call admission and live bindings.

use std::future::Future;
use std::pin::Pin;
use std::sync::RwLock;
use std::time::Duration;

use serde::Serialize;

use crate::admin::LiveKitAdmin;

const PROBE_ROOM_PREFIX: &str = "waddle-probe-~";
const PROBE_ROOM_EMPTY_TIMEOUT_SECS: u32 = 30;
const CAPTION_RPC_TIMEOUT: Duration = Duration::from_secs(5);
const CAPTION_JOIN_TIMEOUT: Duration = Duration::from_secs(15);
const CAPTION_POLL_INTERVAL: Duration = Duration::from_millis(500);
/// Allows the active probe's three RPC deadlines and its join window to
/// finish, including deletion after a timeout.
pub const CAPTION_PROBE_TIMEOUT: Duration = Duration::from_secs(35);

/// A throwaway LiveKit room. The tilde keeps it outside the CallId namespace.
#[derive(Debug)]
pub struct ProbeRoomName(String);

impl ProbeRoomName {
    fn random() -> Self {
        Self(format!(
            "{PROBE_ROOM_PREFIX}{}",
            uuid::Uuid::new_v4().simple()
        ))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn matches(name: &str) -> bool {
        name.strip_prefix(PROBE_ROOM_PREFIX)
            .filter(|suffix| suffix.len() == 32)
            .and_then(|suffix| uuid::Uuid::try_parse(suffix).ok())
            .is_some_and(|id| id.get_version() == Some(uuid::Version::Random))
    }
}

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

/// LiveKit probe seam. A request error reports Failing.
pub trait CompanionProbeApi: Send + Sync {
    fn probe<'a>(
        &'a self,
        sfu: &'a crate::TenantSfu,
        companion: Companion,
        worker: Option<&'a CaptionWorkerName>,
    ) -> CompanionProbeFuture<'a>;
}

/// Probe the configured worker through the SFU's own admin client.
pub struct LiveKitCompanionApi;

impl CompanionProbeApi for LiveKitCompanionApi {
    fn probe<'a>(
        &'a self,
        sfu: &'a crate::TenantSfu,
        companion: Companion,
        worker: Option<&'a CaptionWorkerName>,
    ) -> CompanionProbeFuture<'a> {
        Box::pin(async move {
            match companion {
                Companion::Version => CompanionStatus::missing(
                    "server version is not verifiable through the LiveKit API",
                ),
                Companion::Recorder => CompanionStatus::missing(
                    "recorder readiness will be proven by a short recording to the storage target in #3642",
                ),
                Companion::Captions => match worker {
                    None => CompanionStatus::missing("caption worker name is not configured"),
                    Some(worker) => {
                        // A caller dropping the observation must not cancel room cleanup.
                        let (sfu, worker) = (sfu.clone(), worker.clone());
                        tokio::spawn(async move { probe_captions(&sfu, &worker).await })
                            .await
                            .unwrap_or(CompanionStatus::failing("caption probe task failed"))
                    }
                },
            }
        })
    }
}

async fn probe_captions(sfu: &crate::TenantSfu, worker: &CaptionWorkerName) -> CompanionStatus {
    let room = ProbeRoomName::random();
    let status = check_caption_agent(sfu.companion_admin().as_ref(), &room, worker).await;

    // A timed-out CreateRoom may have succeeded remotely. Always attempt
    // deletion, using the provider's current credentials in case they rotated.
    let admin = sfu.companion_admin();
    if !matches!(
        tokio::time::timeout(CAPTION_RPC_TIMEOUT, admin.delete_probe_room(&room)).await,
        Ok(Ok(()))
    ) {
        tracing::warn!(
            room = room.as_str(),
            "could not delete LiveKit caption probe room"
        );
    }
    status
}

async fn check_caption_agent(
    admin: &dyn LiveKitAdmin,
    room: &ProbeRoomName,
    worker: &CaptionWorkerName,
) -> CompanionStatus {
    // CreateDispatch auto-creates a default room only when enabled on the SFU.
    if !matches!(
        tokio::time::timeout(
            CAPTION_RPC_TIMEOUT,
            admin.create_probe_room(room, PROBE_ROOM_EMPTY_TIMEOUT_SECS),
        )
        .await,
        Ok(Ok(()))
    ) {
        return CompanionStatus::failing("could not create caption probe room");
    }
    if !matches!(
        tokio::time::timeout(
            CAPTION_RPC_TIMEOUT,
            admin.dispatch_probe_agent(room, worker)
        )
        .await,
        Ok(Ok(()))
    ) {
        return CompanionStatus::failing("could not dispatch caption worker");
    }

    let joined = tokio::time::timeout(CAPTION_JOIN_TIMEOUT, async {
        loop {
            if admin.probe_agent_joined(room, worker).await? {
                return Ok::<(), crate::SfuError>(());
            }
            tokio::time::sleep(CAPTION_POLL_INTERVAL).await;
        }
    })
    .await;
    match joined {
        Ok(Ok(())) => CompanionStatus::ready("caption worker joined probe room"),
        Ok(Err(_)) => CompanionStatus::failing("could not list caption probe participants"),
        Err(_) => CompanionStatus::failing("timed out waiting for caption worker to join"),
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
        Self::collect_scheduled(api, sfu, worker, timeout, Some(timeout)).await
    }

    /// Collect the metadata statuses and keep the last caption status when
    /// the active probe is between runs.
    pub async fn collect_scheduled(
        api: &dyn CompanionProbeApi,
        sfu: &crate::TenantSfu,
        worker: Option<&CaptionWorkerName>,
        timeout: Duration,
        captions_timeout: Option<Duration>,
    ) -> CompanionResults {
        let probe = |companion, timeout| async move {
            tokio::time::timeout(timeout, api.probe(sfu, companion, worker))
                .await
                .unwrap_or(CompanionStatus::failing("probe timed out"))
        };
        let (version, recorder, captions) = tokio::join!(
            probe(Companion::Version, timeout),
            probe(Companion::Recorder, timeout),
            async {
                match captions_timeout {
                    Some(timeout) => probe(Companion::Captions, timeout).await,
                    None => sfu.companions().snapshot().status(Companion::Captions),
                }
            },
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
