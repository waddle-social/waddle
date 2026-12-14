//! Companion observations are independent of call admission and live bindings.

use std::future::Future;
use std::pin::Pin;
use std::sync::RwLock;
use std::time::Duration;

use chrono::Utc;
use serde::Serialize;

use crate::admin::CaptionProbeAdmin;
use crate::SfuError;

const PROBE_ROOM_PREFIX: &str = "waddle-probe-~";
const PROBE_ROOM_EMPTY_TIMEOUT_SECS: u32 = 30;
const PROBE_ROOM_MAX_AGE: chrono::Duration = chrono::Duration::minutes(2);
const MAX_STALE_ROOM_DELETIONS: usize = 4;
const CAPTION_RPC_TIMEOUT: Duration = Duration::from_secs(5);
const CAPTION_JOIN_TIMEOUT: Duration = Duration::from_secs(15);
const CAPTION_POLL_INTERVAL: Duration = Duration::from_millis(500);
/// Allows the active probe's three RPC deadlines and its join window to
/// finish, including deletion after a timeout.
pub const CAPTION_PROBE_TIMEOUT: Duration = Duration::from_secs(35);

/// A throwaway LiveKit room. The tilde keeps it outside the CallId namespace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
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

    pub fn parse(name: String) -> Option<Self> {
        Self::matches(&name).then_some(Self(name))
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
    Recorder,
    Captions,
}

impl Companion {
    pub const ALL: [Self; 2] = [Self::Recorder, Self::Captions];

    const fn index(self) -> usize {
        match self {
            Self::Recorder => 0,
            Self::Captions => 1,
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
                Companion::Recorder => CompanionStatus::missing(
                    "recorder readiness is proven by a short recording to the storage target, which is not available yet",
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
    let Some(admin) = sfu.caption_probe_admin() else {
        return CompanionStatus::failing("caption probe admin is unavailable");
    };
    let room = ProbeRoomName::random();
    // Clean up old rooms while the current probe waits for the worker.
    let (status, ()) = tokio::join!(
        async {
            let status = check_caption_agent(admin.as_ref(), &room, worker).await;
            // CreateRoom may succeed remotely after it times out here. Always
            // attempt deletion with the latest credentials.
            let current_admin = sfu.caption_probe_admin();
            delete_probe_room(current_admin.as_deref().unwrap_or(admin.as_ref()), &room).await;
            status
        },
        delete_stale_probe_rooms(admin.as_ref(), &room),
    );
    status
}

async fn caption_rpc<T>(request: impl Future<Output = Result<T, SfuError>>) -> Option<T> {
    tokio::time::timeout(CAPTION_RPC_TIMEOUT, request)
        .await
        .ok()?
        .ok()
}

async fn delete_probe_room(admin: &dyn CaptionProbeAdmin, room: &ProbeRoomName) {
    if caption_rpc(admin.delete_probe_room(room)).await.is_none() {
        tracing::warn!(
            room = room.as_str(),
            "could not delete LiveKit caption probe room"
        );
    }
}

async fn delete_stale_probe_rooms(admin: &dyn CaptionProbeAdmin, active_room: &ProbeRoomName) {
    let Some(rooms) = caption_rpc(admin.list_probe_rooms()).await else {
        tracing::warn!("could not list LiveKit caption probe rooms for cleanup");
        return;
    };
    let cutoff = Utc::now() - PROBE_ROOM_MAX_AGE;
    let deletions = rooms
        .into_iter()
        .filter(|room| room.created_at < cutoff && &room.name != active_room)
        .take(MAX_STALE_ROOM_DELETIONS)
        .map(|room| async move {
            tracing::debug!(
                room = room.name.as_str(),
                "deleting stale LiveKit caption probe room"
            );
            delete_probe_room(admin, &room.name).await;
        });
    futures::future::join_all(deletions).await;
}

async fn check_caption_agent(
    admin: &dyn CaptionProbeAdmin,
    room: &ProbeRoomName,
    worker: &CaptionWorkerName,
) -> CompanionStatus {
    // CreateDispatch auto-creates a default room only when enabled on the SFU.
    if caption_rpc(admin.create_probe_room(room, PROBE_ROOM_EMPTY_TIMEOUT_SECS))
        .await
        .is_none()
    {
        return CompanionStatus::failing("could not create caption probe room");
    }
    if caption_rpc(admin.dispatch_probe_agent(room, worker))
        .await
        .is_none()
    {
        return CompanionStatus::failing("could not dispatch caption worker");
    }

    let joined = tokio::time::timeout(CAPTION_JOIN_TIMEOUT, async {
        loop {
            if admin.probe_agent_joined(room, worker).await? {
                return Ok::<(), SfuError>(());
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
    recorder: CompanionStatus,
    captions: CompanionStatus,
}

impl Default for CompanionResults {
    fn default() -> Self {
        let pending = CompanionStatus::missing("probe has not run yet");
        Self {
            recorder: pending,
            captions: pending,
        }
    }
}

impl CompanionResults {
    pub const fn status(&self, companion: Companion) -> CompanionStatus {
        match companion {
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
    ever_ready: [bool; Companion::ALL.len()],
    observed: bool,
}

impl CompanionSnapshot {
    /// Whether a probe pass has published results for this SFU instance.
    pub const fn observed(&self) -> bool {
        self.observed
    }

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
    /// Collect without publishing so a caller can discard stale results.
    /// Keep the last caption status when the active probe is between runs.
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
        let captions = async {
            match captions_timeout {
                Some(timeout) => probe(Companion::Captions, timeout).await,
                None => sfu.companions().snapshot().status(Companion::Captions),
            }
        };
        let (recorder, captions) = tokio::join!(probe(Companion::Recorder, timeout), captions);
        CompanionResults { recorder, captions }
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
        snapshot.observed = true;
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
