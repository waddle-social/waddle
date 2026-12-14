use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::Utc;
use jid::BareJid;

use waddle_sfu::{
    AccountSfuRoute, AdminCallSite, ApiKey, ApiSecret, CallId, CallRoomOwner, CaptionProbeAdmin,
    CaptionWorkerName, Companion, CompanionProbeApi, CompanionProbeFuture, CompanionProbes,
    CompanionResults, CompanionState, CompanionStatus, DedicatedSfus, Identity, ListedProbeRoom,
    ListedRoom, LiveKitAdmin, LiveKitCompanionApi, LiveKitSfu, MediaCapabilities, ProbeRoomName,
    RoomOccupancy, SfuConfig, SfuError, SfuRouter, SfuService, TenantSfu, TurnHost,
    TurnSharedSecret, WebsocketUrl,
};

struct FakeApi(Option<CompanionStatus>);

impl CompanionProbeApi for FakeApi {
    fn probe<'a>(
        &'a self,
        _sfu: &'a TenantSfu,
        _companion: Companion,
        _worker: Option<&'a CaptionWorkerName>,
    ) -> CompanionProbeFuture<'a> {
        Box::pin(async {
            match self.0 {
                Some(status) => status,
                None => std::future::pending().await,
            }
        })
    }
}

#[tokio::test]
async fn every_companion_reports_all_states_and_timeout_then_recovers() {
    let sfu = provider("shared.example");
    let probes = sfu.companions();
    let timeout = Duration::from_millis(5);
    for companion in Companion::ALL {
        assert!(!probes.ready(companion));
    }

    for status in [
        CompanionStatus::missing("not installed"),
        CompanionStatus::ready("verified"),
        CompanionStatus::failing("unreachable"),
    ] {
        probes.publish(
            CompanionProbes::collect_scheduled(
                &FakeApi(Some(status)),
                &sfu,
                None,
                timeout,
                Some(timeout),
            )
            .await,
        );
        for companion in Companion::ALL {
            assert_eq!(probes.snapshot().status(companion), status);
            assert_eq!(
                probes.ready(companion),
                status.state == CompanionState::Ready
            );
            assert_eq!(
                probes.snapshot().regressed(companion),
                status.state == CompanionState::Failing
            );
        }
    }

    probes.publish(
        CompanionProbes::collect_scheduled(&FakeApi(None), &sfu, None, timeout, Some(timeout))
            .await,
    );
    for companion in Companion::ALL {
        let snapshot = probes.snapshot();
        assert_eq!(
            snapshot.status(companion),
            CompanionStatus::failing("probe timed out")
        );
        assert!(snapshot.regressed(companion));
        assert!(!probes.ready(companion));
    }

    probes.publish(
        CompanionProbes::collect_scheduled(
            &FakeApi(Some(CompanionStatus::ready("recovered"))),
            &sfu,
            None,
            timeout,
            Some(timeout),
        )
        .await,
    );
    for companion in Companion::ALL {
        assert!(probes.ready(companion));
        assert!(!probes.snapshot().regressed(companion));
    }

    // A previously verified companion that disappears is also a regression.
    probes.publish(
        CompanionProbes::collect_scheduled(
            &FakeApi(Some(CompanionStatus::missing("gone"))),
            &sfu,
            None,
            timeout,
            Some(timeout),
        )
        .await,
    );
    for companion in Companion::ALL {
        assert!(!probes.ready(companion));
        assert!(probes.snapshot().regressed(companion));
    }
}

type AdminResult<'a, T> = Pin<Box<dyn Future<Output = Result<T, SfuError>> + Send + 'a>>;

#[derive(Clone, Copy)]
enum ProbeOutcome {
    Join,
    CreateError,
    DispatchError,
    ListError,
    Timeout,
}

struct ProbeAdmin {
    outcome: ProbeOutcome,
    requests: Mutex<Vec<(&'static str, String)>>,
    listed_rooms: Mutex<Vec<ListedProbeRoom>>,
    room_listings: AtomicUsize,
    block_stale_deletions: bool,
}

impl ProbeAdmin {
    fn new(outcome: ProbeOutcome) -> Self {
        Self {
            outcome,
            requests: Mutex::default(),
            listed_rooms: Mutex::default(),
            room_listings: AtomicUsize::default(),
            block_stale_deletions: false,
        }
    }

    fn record(&self, operation: &'static str, room: &ProbeRoomName) {
        self.requests
            .lock()
            .expect("requests")
            .push((operation, room.as_str().to_owned()));
    }
}

impl CaptionProbeAdmin for ProbeAdmin {
    fn create_probe_room<'a>(
        &'a self,
        room: &'a ProbeRoomName,
        empty_timeout: u32,
    ) -> AdminResult<'a, ()> {
        Box::pin(async move {
            assert_eq!(empty_timeout, 30);
            self.record("create", room);
            match self.outcome {
                ProbeOutcome::CreateError => Err(SfuError::BindingUnavailable),
                _ => Ok(()),
            }
        })
    }

    fn dispatch_probe_agent<'a>(
        &'a self,
        room: &'a ProbeRoomName,
        worker: &'a CaptionWorkerName,
    ) -> AdminResult<'a, ()> {
        Box::pin(async move {
            assert_eq!(worker.as_str(), "caption-worker");
            self.record("dispatch", room);
            match self.outcome {
                ProbeOutcome::DispatchError => Err(SfuError::BindingUnavailable),
                _ => Ok(()),
            }
        })
    }

    fn probe_agent_joined<'a>(
        &'a self,
        room: &'a ProbeRoomName,
        worker: &'a CaptionWorkerName,
    ) -> AdminResult<'a, bool> {
        Box::pin(async move {
            assert_eq!(worker.as_str(), "caption-worker");
            self.record("list", room);
            match self.outcome {
                ProbeOutcome::ListError => Err(SfuError::BindingUnavailable),
                ProbeOutcome::Join => {
                    let requests = self.requests.lock().expect("requests");
                    Ok(requests.iter().filter(|(op, _)| *op == "list").count() >= 2)
                }
                _ => Ok(false),
            }
        })
    }

    fn delete_probe_room<'a>(&'a self, room: &'a ProbeRoomName) -> AdminResult<'a, ()> {
        Box::pin(async move {
            self.record("delete", room);
            let created_in_pass = self
                .requests
                .lock()
                .expect("requests")
                .iter()
                .any(|(op, name)| *op == "create" && name == room.as_str());
            if self.block_stale_deletions && !created_in_pass {
                std::future::pending().await
            } else {
                Ok(())
            }
        })
    }

    fn list_probe_rooms(&self) -> AdminResult<'_, Vec<ListedProbeRoom>> {
        Box::pin(async {
            self.room_listings.fetch_add(1, Ordering::Relaxed);
            Ok(std::mem::take(
                &mut *self.listed_rooms.lock().expect("rooms"),
            ))
        })
    }
}

impl LiveKitAdmin for ProbeAdmin {
    fn list_rooms(&self, _: AdminCallSite) -> AdminResult<'_, Vec<ListedRoom>> {
        panic!("a caption probe must not use the call admin")
    }

    fn remove_participant<'a>(
        &'a self,
        _: AdminCallSite,
        _: &'a CallId,
        _: &'a Identity,
    ) -> AdminResult<'a, ()> {
        panic!("a caption probe must not remove call participants")
    }

    fn delete_room<'a>(&'a self, _: AdminCallSite, _: &'a CallId) -> AdminResult<'a, ()> {
        panic!("a caption probe must not delete call rooms")
    }

    fn update_participant<'a>(
        &'a self,
        _: AdminCallSite,
        _: &'a CallId,
        _: &'a Identity,
        _: MediaCapabilities,
    ) -> AdminResult<'a, ()> {
        panic!("a caption probe must not update call participants")
    }

    fn room_publications<'a>(
        &'a self,
        _: AdminCallSite,
        _: &'a CallId,
    ) -> AdminResult<'a, Vec<waddle_sfu::ParticipantPublications>> {
        panic!("unexpected call publication listing")
    }

    fn mute_published_track<'a>(
        &'a self,
        _: AdminCallSite,
        _: &'a CallId,
        _: &'a Identity,
        _: &'a waddle_sfu::TrackSid,
    ) -> AdminResult<'a, waddle_sfu::TrackMuteOutcome> {
        panic!("unexpected track mute")
    }

    fn room_occupancy<'a>(
        &'a self,
        _: AdminCallSite,
        _: &'a CallId,
    ) -> AdminResult<'a, RoomOccupancy> {
        panic!("a caption probe must not use call occupancy")
    }
}

fn provider_with_probe_admin(admin: &Arc<ProbeAdmin>) -> TenantSfu {
    TenantSfu::new(Arc::new(LiveKitSfu::with_admins(
        config("shared.example"),
        admin.clone(),
        Some(admin.clone()),
    )))
}

#[tokio::test(start_paused = true)]
async fn caption_probe_reaps_stale_rooms_and_leaves_recent_probes_alone() {
    const STALE: &str = "waddle-probe-~f3fd8debfe7d49c6ac0f8e633e0fc89a";
    const RECENT: &str = "waddle-probe-~e7cb558365ec4bacbdd4b77b2f376c12";
    let admin = Arc::new(ProbeAdmin::new(ProbeOutcome::Join));
    let now = Utc::now();
    *admin.listed_rooms.lock().expect("rooms") = vec![
        ListedProbeRoom {
            name: ProbeRoomName::parse(STALE.to_owned()).expect("probe room"),
            created_at: now - chrono::Duration::seconds(121),
        },
        ListedProbeRoom {
            name: ProbeRoomName::parse(RECENT.to_owned()).expect("probe room"),
            created_at: now - chrono::Duration::seconds(30),
        },
    ];
    let sfu = provider_with_probe_admin(&admin);
    let worker = CaptionWorkerName::new("caption-worker").expect("worker name");
    assert_eq!(
        LiveKitCompanionApi
            .probe(&sfu, Companion::Captions, Some(&worker))
            .await
            .state,
        CompanionState::Ready
    );

    let requests = admin.requests.lock().expect("requests");
    assert_eq!(admin.room_listings.load(Ordering::Relaxed), 1);
    assert!(requests
        .iter()
        .any(|(op, room)| *op == "delete" && room == STALE));
    assert!(requests.iter().all(|(_, room)| room != RECENT));
}

#[tokio::test(start_paused = true)]
async fn caption_probe_caps_cleanup_attempts_and_ignores_cleanup_timeouts() {
    let admin = Arc::new(ProbeAdmin {
        block_stale_deletions: true,
        ..ProbeAdmin::new(ProbeOutcome::Join)
    });
    let created_at = Utc::now() - chrono::Duration::minutes(3);
    *admin.listed_rooms.lock().expect("rooms") = (0..8)
        .map(|id| ListedProbeRoom {
            name: ProbeRoomName::parse(format!(
                "waddle-probe-~f3fd8debfe7d49c6ac0f8e633e0fc8{id:02x}"
            ))
            .expect("probe room"),
            created_at,
        })
        .collect();
    let sfu = provider_with_probe_admin(&admin);
    let worker = CaptionWorkerName::new("caption-worker").expect("worker name");
    let started = tokio::time::Instant::now();
    let status = LiveKitCompanionApi
        .probe(&sfu, Companion::Captions, Some(&worker))
        .await;
    assert_eq!(status.state, CompanionState::Ready);
    assert!(started.elapsed() < Duration::from_secs(6));
    let requests = admin.requests.lock().expect("requests");
    // Four stale rooms and the room created by this probe.
    assert_eq!(requests.iter().filter(|(op, _)| *op == "delete").count(), 5);
}

#[test]
fn companion_results_serialize_only_observable_requirements() {
    let results = serde_json::to_value(CompanionResults::default()).expect("serialize results");
    let fields = results.as_object().expect("status object");
    assert_eq!(fields.len(), 2, "{fields:?}");
    assert!(fields.contains_key("captions"));
    assert!(fields.contains_key("recorder"));
}

#[tokio::test(start_paused = true)]
async fn caption_probe_verifies_the_agent_join_and_deletes_the_room_on_each_outcome() {
    let worker = CaptionWorkerName::new("caption-worker").expect("worker name");
    let mut probe_rooms = std::collections::HashSet::new();
    for (outcome, status, requests_before_delete) in [
        (
            ProbeOutcome::Join,
            CompanionStatus::ready("caption worker joined probe room"),
            &["create", "dispatch", "list", "list"][..],
        ),
        (
            ProbeOutcome::CreateError,
            CompanionStatus::failing("could not create caption probe room"),
            &["create"],
        ),
        (
            ProbeOutcome::DispatchError,
            CompanionStatus::failing("could not dispatch caption worker"),
            &["create", "dispatch"],
        ),
        (
            ProbeOutcome::ListError,
            CompanionStatus::failing("could not list caption probe participants"),
            &["create", "dispatch", "list"],
        ),
        (
            ProbeOutcome::Timeout,
            CompanionStatus::failing("timed out waiting for caption worker to join"),
            &["create", "dispatch", "list"],
        ),
    ] {
        let admin = Arc::new(ProbeAdmin::new(outcome));
        let sfu = provider_with_probe_admin(&admin);
        let started = tokio::time::Instant::now();
        let status_observed = LiveKitCompanionApi
            .probe(&sfu, Companion::Captions, Some(&worker))
            .await;
        assert_eq!(status_observed, status);
        let requests = admin.requests.lock().expect("requests");
        let operations: Vec<_> = requests.iter().map(|(op, _)| *op).collect();
        assert_eq!(operations.last(), Some(&"delete"));
        assert!(operations.starts_with(requests_before_delete));
        match outcome {
            ProbeOutcome::Timeout => {
                assert!((Duration::from_secs(15)..Duration::from_millis(15_010))
                    .contains(&started.elapsed()));
                assert!(operations[2..operations.len() - 1]
                    .iter()
                    .all(|op| *op == "list"));
            }
            _ => assert_eq!(operations.len(), requests_before_delete.len() + 1),
        }
        let room = &requests[0].1;
        assert!(room.starts_with("waddle-probe-"));
        assert!(ProbeRoomName::matches(room));
        assert!(CallId::try_new(room.clone()).is_err());
        assert!(requests.iter().all(|(_, name)| name == room));
        assert!(probe_rooms.insert(room.clone()));
    }
}

#[tokio::test]
async fn unavailable_recorder_and_unconfigured_caption_worker_make_no_requests() {
    let admin = Arc::new(ProbeAdmin::new(ProbeOutcome::Join));
    let sfu = provider_with_probe_admin(&admin);
    let timeout = Duration::from_secs(1);
    let results = CompanionProbes::collect_scheduled(
        &LiveKitCompanionApi,
        &sfu,
        None,
        timeout,
        Some(timeout),
    )
    .await;
    assert_eq!(
        results.status(Companion::Recorder),
        CompanionStatus::missing(
            "recorder readiness is proven by a short recording to the storage target, which is not available yet"
        )
    );
    assert_eq!(
        results.status(Companion::Captions),
        CompanionStatus::missing("caption worker name is not configured")
    );
    assert!(admin.requests.lock().expect("requests").is_empty());
    assert_eq!(admin.room_listings.load(Ordering::Relaxed), 0);
}

#[tokio::test(start_paused = true)]
async fn dropping_the_caption_observation_still_deletes_the_room() {
    let admin = Arc::new(ProbeAdmin::new(ProbeOutcome::Timeout));
    let sfu = provider_with_probe_admin(&admin);
    let worker = CaptionWorkerName::new("caption-worker").expect("worker name");
    let observation = tokio::spawn(async move {
        LiveKitCompanionApi
            .probe(&sfu, Companion::Captions, Some(&worker))
            .await
    });
    tokio::time::sleep(Duration::from_millis(1)).await;
    assert_eq!(
        admin
            .requests
            .lock()
            .expect("requests")
            .last()
            .map(|(op, _)| *op),
        Some("list")
    );
    observation.abort();
    assert!(observation
        .await
        .expect_err("aborted waiter")
        .is_cancelled());

    tokio::time::sleep(Duration::from_secs(16)).await;
    assert_eq!(
        admin
            .requests
            .lock()
            .expect("requests")
            .last()
            .map(|(op, _)| *op),
        Some("delete")
    );
}

struct Routes(Arc<TenantSfu>);

impl DedicatedSfus for Routes {
    fn for_room(&self, _: Option<&CallRoomOwner>) -> Option<Arc<TenantSfu>> {
        None
    }

    fn for_account(&self, account: &BareJid) -> Option<Arc<TenantSfu>> {
        (account.domain().as_str() == "dedicated.example").then(|| self.0.clone())
    }

    fn account_route(&self, account: &BareJid) -> AccountSfuRoute {
        match account.domain().as_str() {
            "dedicated.example" => AccountSfuRoute::Dedicated(self.0.clone()),
            "shared.example" => AccountSfuRoute::Shared,
            _ => AccountSfuRoute::Unavailable,
        }
    }

    fn all(&self) -> Vec<Arc<TenantSfu>> {
        vec![self.0.clone()]
    }
}

fn config(host: &str) -> SfuConfig {
    let secret = ApiSecret::from_text("fake-test-only-secret-32-bytes-long").expect("secret");
    SfuConfig {
        api_key: ApiKey::new(host),
        api_secret: secret.clone(),
        webhook_api_key: None,
        webhook_secret: secret,
        ws_url: WebsocketUrl::try_new(format!("wss://{host}/").parse().expect("url"))
            .expect("ws url"),
        turn_host: TurnHost::new(host),
        turn_tls_port: 443,
        turn_udp_port: 3478,
        turn_shared_secret: TurnSharedSecret::from_text("test-only-turn-secret"),
        token_ttl: chrono::Duration::seconds(120),
        turn_ttl: chrono::Duration::hours(1),
    }
}

fn provider(host: &str) -> Arc<TenantSfu> {
    Arc::new(TenantSfu::new(Arc::new(
        LiveKitSfu::try_new(config(host)).expect("test provider"),
    )))
}

async fn publish(sfu: &TenantSfu, status: CompanionStatus) {
    let timeout = Duration::from_secs(1);
    sfu.companions().publish(
        CompanionProbes::collect_scheduled(
            &FakeApi(Some(status)),
            sfu,
            None,
            timeout,
            Some(timeout),
        )
        .await,
    );
}

#[tokio::test]
async fn current_tenant_gate_recovers_without_changing_call_availability() {
    let shared = provider("shared.example");
    let dedicated = provider("dedicated.example");
    let router = SfuRouter::new(Some((*shared).clone()), Arc::new(Routes(dedicated.clone())));
    let alice: BareJid = "alice@dedicated.example".parse().expect("jid");
    let bob: BareJid = "bob@shared.example".parse().expect("jid");
    let blocked: BareJid = "carol@disabled.example".parse().expect("jid");

    publish(&shared, CompanionStatus::ready("verified")).await;
    for companion in Companion::ALL {
        assert!(router.companion_ready(&bob, companion));
        assert!(!router.companion_ready(&alice, companion));
        assert!(!router.companion_ready(&blocked, companion));
    }
    publish(&dedicated, CompanionStatus::ready("verified")).await;
    for companion in Companion::ALL {
        assert!(router.companion_ready(&alice, companion));
    }
    publish(&dedicated, CompanionStatus::failing("unreachable")).await;
    for companion in Companion::ALL {
        assert!(!router.companion_ready(&alice, companion));
        assert!(router.companion_ready(&bob, companion));
    }
    assert!(router.serves_calls(&alice));
    assert!(router.serves_calls(&bob));

    publish(&dedicated, CompanionStatus::ready("recovered")).await;
    for companion in Companion::ALL {
        assert!(router.companion_ready(&alice, companion));
        assert!(router.companion_ready(&bob, companion));
    }
}

struct TargetApi;

impl CompanionProbeApi for TargetApi {
    fn probe<'a>(
        &'a self,
        sfu: &'a TenantSfu,
        companion: Companion,
        worker: Option<&'a CaptionWorkerName>,
    ) -> CompanionProbeFuture<'a> {
        Box::pin(async move {
            match (sfu.endpoint().as_str(), companion) {
                ("wss://shared.example/", _) => CompanionStatus::ready("shared verified"),
                (_, Companion::Recorder) => CompanionStatus::failing("recorder unavailable"),
                (_, Companion::Captions)
                    if worker.is_some_and(|name| name.as_str() == "caption-worker") =>
                {
                    CompanionStatus::ready("named worker verified")
                }
                (_, Companion::Captions) => CompanionStatus::missing("worker not configured"),
            }
        })
    }
}

#[tokio::test]
async fn same_api_observes_each_sfu_and_companion_independently() {
    let shared = provider("shared.example");
    let dedicated = provider("dedicated.example");
    let worker = CaptionWorkerName::new("caption-worker").expect("name");
    let timeout = Duration::from_secs(1);
    let (shared_results, dedicated_results) = tokio::join!(
        CompanionProbes::collect_scheduled(
            &TargetApi,
            &shared,
            Some(&worker),
            timeout,
            Some(timeout)
        ),
        CompanionProbes::collect_scheduled(
            &TargetApi,
            &dedicated,
            Some(&worker),
            timeout,
            Some(timeout)
        ),
    );
    for companion in Companion::ALL {
        assert_eq!(
            shared_results.status(companion).state,
            CompanionState::Ready
        );
    }
    assert_eq!(
        dedicated_results.status(Companion::Recorder).state,
        CompanionState::Failing
    );
    assert_eq!(
        dedicated_results.status(Companion::Captions).state,
        CompanionState::Ready
    );
}
