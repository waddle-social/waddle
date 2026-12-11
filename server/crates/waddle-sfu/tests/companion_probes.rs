use std::sync::Arc;
use std::time::Duration;

use jid::BareJid;

use waddle_sfu::{
    AccountSfuRoute, ApiKey, ApiSecret, CallRoomOwner, CaptionWorkerName, Companion,
    CompanionProbeApi, CompanionProbeFuture, CompanionProbes, CompanionState, CompanionStatus,
    DedicatedSfus, LiveKitCompanionApi, LiveKitSfu, SfuConfig, SfuRouter, SfuService, TenantSfu,
    TurnHost, TurnSharedSecret, WebsocketUrl,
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
        probes.publish(CompanionProbes::collect(&FakeApi(Some(status)), &sfu, None, timeout).await);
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

    probes.publish(CompanionProbes::collect(&FakeApi(None), &sfu, None, timeout).await);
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
        CompanionProbes::collect(
            &FakeApi(Some(CompanionStatus::ready("recovered"))),
            &sfu,
            None,
            timeout,
        )
        .await,
    );
    for companion in Companion::ALL {
        assert!(probes.ready(companion));
        assert!(!probes.snapshot().regressed(companion));
    }

    // A previously verified companion that disappears is also a regression.
    probes.publish(
        CompanionProbes::collect(
            &FakeApi(Some(CompanionStatus::missing("gone"))),
            &sfu,
            None,
            timeout,
        )
        .await,
    );
    for companion in Companion::ALL {
        assert!(!probes.ready(companion));
        assert!(probes.snapshot().regressed(companion));
    }
}

#[tokio::test]
async fn unsupported_livekit_introspection_never_claims_readiness() {
    let timeout = Duration::from_millis(50);
    let sfu = provider("shared.example");
    let worker = CaptionWorkerName::new("caption-worker").expect("worker name");
    let without = CompanionProbes::collect(&LiveKitCompanionApi, &sfu, None, timeout).await;
    let with = CompanionProbes::collect(&LiveKitCompanionApi, &sfu, Some(&worker), timeout).await;
    for companion in Companion::ALL {
        assert_eq!(with.status(companion).state, CompanionState::Missing);
        assert_eq!(without.status(companion).state, CompanionState::Missing);
        assert!(!with.status(companion).reason.is_empty());
    }
    assert_ne!(
        without.status(Companion::Captions).reason,
        with.status(Companion::Captions).reason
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

fn provider(host: &str) -> Arc<TenantSfu> {
    let secret = ApiSecret::from_text("fake-test-only-secret-32-bytes-long").expect("secret");
    let config = SfuConfig {
        api_key: ApiKey::new(host),
        api_secret: secret.clone(),
        webhook_secret: secret,
        ws_url: WebsocketUrl::try_new(format!("wss://{host}/").parse().expect("url"))
            .expect("ws url"),
        turn_host: TurnHost::new(host),
        turn_tls_port: 443,
        turn_udp_port: 3478,
        turn_shared_secret: TurnSharedSecret::from_text("test-only-turn-secret"),
        token_ttl: chrono::Duration::seconds(120),
        turn_ttl: chrono::Duration::hours(1),
    };
    Arc::new(TenantSfu::new(Arc::new(
        LiveKitSfu::try_new(config).expect("test provider"),
    )))
}

async fn publish(sfu: &TenantSfu, status: CompanionStatus) {
    sfu.companions().publish(
        CompanionProbes::collect(&FakeApi(Some(status)), sfu, None, Duration::from_secs(1)).await,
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
                (_, Companion::Version) => CompanionStatus::missing("no version"),
                (_, Companion::Recorder) => CompanionStatus::failing("worker unavailable"),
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
        CompanionProbes::collect(&TargetApi, &shared, Some(&worker), timeout),
        CompanionProbes::collect(&TargetApi, &dedicated, Some(&worker), timeout),
    );
    for companion in Companion::ALL {
        assert_eq!(
            shared_results.status(companion).state,
            CompanionState::Ready
        );
    }
    assert_eq!(
        dedicated_results.status(Companion::Version).state,
        CompanionState::Missing
    );
    assert_eq!(
        dedicated_results.status(Companion::Recorder).state,
        CompanionState::Failing
    );
    assert_eq!(
        dedicated_results.status(Companion::Captions).state,
        CompanionState::Ready
    );
}
