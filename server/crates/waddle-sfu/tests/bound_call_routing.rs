use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration as StdDuration;

use chrono::Duration;
use jid::BareJid;
use tokio::sync::watch;
use tokio::sync::Notify;
use waddle_sfu::{
    AdminCallSite, ApiKey, ApiSecret, CallBindingId, CallId, CallRoomOwner, DedicatedSfus,
    Identity, Jti, JtiHash, ListedRoom, ListedRoomName, LiveKitAdmin, LiveKitSfu, LiveParticipant,
    MediaCapabilities, MintGrant, ObservedCallSids, RevokedTokenBatch, RevokedTokenReceipt,
    RevokedTokenSink, RoomOccupancy, SessionBinding, SessionPublication, SessionScopedTeardown,
    SfuConfig, SfuError, SfuReconciler, SfuRouter, SfuService, SidObservationDisposition,
    TeardownDisposition, TenantCallsPolicy, TenantSfu, TurnHost, TurnSharedSecret, WebsocketUrl,
};
use waddle_xmpp_core::OccupancySessionGeneration;

#[derive(Default)]
struct MutableDedicated(Mutex<Option<Arc<TenantSfu>>>);

impl MutableDedicated {
    fn set(&self, sfu: Option<Arc<TenantSfu>>) {
        *self.0.lock().expect("dedicated fixture lock") = sfu;
    }
}

impl DedicatedSfus for MutableDedicated {
    fn for_room(&self, _owner: Option<&CallRoomOwner>) -> Option<Arc<TenantSfu>> {
        self.0.lock().expect("dedicated fixture lock").clone()
    }

    fn for_account(&self, _account: &BareJid) -> Option<Arc<TenantSfu>> {
        self.for_room(None)
    }

    fn all(&self) -> Vec<Arc<TenantSfu>> {
        self.for_room(None).into_iter().collect()
    }
}

type AdminFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, SfuError>> + Send + 'a>>;

#[derive(Default)]
struct ListingAdmin {
    rooms: Vec<(CallId, Identity)>,
    bindings: Mutex<HashMap<CallId, CallBindingId>>,
    probed: Mutex<Vec<CallId>>,
    list_gate: Mutex<Option<Arc<ListGate>>>,
}

#[derive(Default)]
struct ListGate {
    entered: Notify,
    release: Notify,
}

impl LiveKitAdmin for ListingAdmin {
    fn list_rooms(&self, _site: AdminCallSite) -> AdminFuture<'_, Vec<ListedRoom>> {
        Box::pin(async {
            let gate = self.list_gate.lock().expect("listing fixture lock").take();
            if let Some(gate) = gate {
                gate.entered.notify_one();
                gate.release.notified().await;
            }
            Ok(self
                .rooms
                .iter()
                .map(|(id, _)| ListedRoom {
                    name: ListedRoomName::Waddle(id.clone()),
                    sid: None,
                    num_participants: Some(1),
                })
                .collect())
        })
    }

    fn remove_participant<'a>(
        &'a self,
        _site: AdminCallSite,
        _: &'a CallId,
        _: &'a Identity,
    ) -> AdminFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn delete_room<'a>(&'a self, _site: AdminCallSite, _: &'a CallId) -> AdminFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn update_participant<'a>(
        &'a self,
        _site: AdminCallSite,
        _: &'a CallId,
        _: &'a Identity,
        _: MediaCapabilities,
    ) -> AdminFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn room_publications<'a>(
        &'a self,
        _: AdminCallSite,
        _: &'a CallId,
    ) -> AdminFuture<'a, Vec<waddle_sfu::ParticipantPublications>> {
        panic!("unexpected call publication listing")
    }

    fn mute_published_track<'a>(
        &'a self,
        _: AdminCallSite,
        _: &'a CallId,
        _: &'a Identity,
        _: &'a waddle_sfu::TrackSid,
    ) -> AdminFuture<'a, waddle_sfu::TrackMuteOutcome> {
        panic!("unexpected track mute")
    }

    fn room_occupancy<'a>(
        &'a self,
        _site: AdminCallSite,
        room: &'a CallId,
    ) -> AdminFuture<'a, RoomOccupancy> {
        Box::pin(async move {
            self.probed
                .lock()
                .expect("probe fixture lock")
                .push(room.clone());
            Ok(RoomOccupancy {
                waddle: self
                    .rooms
                    .iter()
                    .filter(|(id, _)| id == room)
                    .map(|(_, identity)| LiveParticipant {
                        jti_hash: None,
                        identity: identity.clone(),
                        participant_sid: None,
                        media_generation: None,
                        binding_id: self
                            .bindings
                            .lock()
                            .expect("binding fixture lock")
                            .get(room)
                            .copied(),
                        media_access: None,
                    })
                    .collect(),
                foreign: 0,
            })
        })
    }
}

#[tokio::test]
async fn reconcile_skips_bindings_created_or_replaced_during_provider_listing() {
    let reused = call("reused-during-list");
    let fresh = call("bound-during-list");
    let legacy = call("unbound-during-list");
    let alice = identity("alice");
    let bob = identity("bob");
    let carol = identity("carol");
    let gate = Arc::new(ListGate::default());
    let admin = Arc::new(ListingAdmin {
        rooms: vec![
            (reused.clone(), alice.clone()),
            (fresh.clone(), bob.clone()),
            (legacy.clone(), carol.clone()),
        ],
        list_gate: Mutex::new(Some(gate.clone())),
        ..ListingAdmin::default()
    });
    let sfu = provider("same-provider.test", admin.clone());
    let dedicated = Arc::new(MutableDedicated::default());
    dedicated.set(Some(sfu.clone()));
    let router = Arc::new(SfuRouter::new(Some((*sfu).clone()), dedicated));
    let first = binding();
    router
        .install_binding(reused.clone(), first, sfu.clone())
        .expect("old binding");
    let pass_router = router.clone();
    let pass =
        tokio::spawn(async move { pass_router.reconcile_active_calls(Duration::zero()).await });
    tokio::time::timeout(StdDuration::from_secs(5), gate.entered.notified())
        .await
        .expect("provider listing started");

    // Even if the selected provider is unchanged, the previous listing
    // did not observe the new call incarnations.
    assert!(router.release_binding(&reused, first));
    router
        .install_binding(reused.clone(), binding(), sfu.clone())
        .expect("successor on same provider");
    router
        .install_binding(fresh.clone(), binding(), sfu)
        .expect("fresh binding");
    gate.release.notify_one();
    let summary = tokio::time::timeout(StdDuration::from_secs(5), pass)
        .await
        .expect("provider pass completed")
        .expect("reconcile task");
    assert_eq!(
        summary.rooms_adopted, 1,
        "only the unchanged legacy room is eligible"
    );
    assert!(!router.has_call_participant(&reused, &alice));
    assert!(!router.has_call_participant(&fresh, &bob));
    assert!(router.has_call_participant(&legacy, &carol));
    let probes = admin.probed.lock().expect("probe fixture lock");
    assert!(!probes.contains(&reused));
    assert!(!probes.contains(&fresh));
    assert!(probes.contains(&legacy));
}

#[test]
fn authoritative_route_repair_compares_the_exact_ended_binding() {
    let room = call("route-repair");
    let stale = binding();
    let ended = binding();
    let successor = binding();
    let shared = provider("shared.test", Arc::new(ListingAdmin::default()));
    let old = provider("old.test", Arc::new(ListingAdmin::default()));
    let new = provider("new.test", Arc::new(ListingAdmin::default()));
    let router = SfuRouter::new(
        Some((*shared).clone()),
        Arc::new(MutableDedicated::default()),
    );
    router
        .install_binding(room.clone(), ended, old.clone())
        .expect("cached ended binding");
    assert!(router
        .replace_ended_binding(room.clone(), stale, successor, Some(new.clone()))
        .is_err());
    assert_eq!(router.binding_id(&room), Some(ended));
    router
        .replace_ended_binding(room.clone(), ended, successor, None)
        .expect("successor reservation replaces old route");
    assert!(
        router.webhook_secret_for_call(&room).is_none(),
        "an unavailable successor never falls back"
    );
    router
        .replace_ended_binding(room.clone(), ended, successor, Some(new.clone()))
        .expect("idempotent repair resolves unavailable successor");
    assert!(
        router
            .replace_ended_binding(room.clone(), ended, successor, Some(old.clone()))
            .is_err(),
        "same successor ID cannot change selected provider"
    );
    assert!(
        router
            .replace_ended_binding(room.clone(), ended, binding(), Some(old))
            .is_err(),
        "a late repair must not replace a different successor"
    );
    router
        .replace_ended_binding(room.clone(), ended, successor, None)
        .expect("idempotent unavailable observation does not demote live provider");
    assert!(Arc::ptr_eq(
        &router.bound_sfu(&room, successor).expect("exact successor"),
        &new
    ));
    assert!(!router.release_binding(&room, ended));

    let absent = call("not-cached");
    let absent_successor = binding();
    router
        .replace_ended_binding(
            absent.clone(),
            binding(),
            absent_successor,
            Some(new.clone()),
        )
        .expect("uncached projection can accept the proven successor");
    assert!(Arc::ptr_eq(
        &router
            .bound_sfu(&absent, absent_successor)
            .expect("installed successor"),
        &new
    ));
}

fn call(room: &str) -> CallId {
    CallId::try_new(format!("{room}@muc.tenant.test")).expect("call id")
}

#[test]
fn production_router_refuses_unbound_calls() {
    let shared = provider("shared.test", Arc::new(ListingAdmin::default()));
    let dedicated = Arc::new(MutableDedicated::default());
    let router = SfuRouter::new(Some((*shared).clone()), dedicated);
    router.require_durable_binding();
    let call = call("durable-room");
    let alice = identity("alice");
    assert!(matches!(
        router.issue_join_token(
            &grant(&router, &call, &alice),
            MediaCapabilities::direct_call_peer()
        ),
        Err(SfuError::BindingUnavailable)
    ));
    assert!(router.teardown_executors().for_call(&call).is_none());
    assert!(router.webhook_secret_for_call(&call).is_none());
    let id = binding();
    router
        .install_binding(call.clone(), id, shared)
        .expect("bind");
    let token = router
        .with_binding_service(&call, id, |sfu| {
            sfu.issue_join_token(
                &grant(sfu.as_ref(), &call, &alice),
                MediaCapabilities::direct_call_peer(),
            )
        })
        .expect("exact route")
        .expect("token");
    assert_eq!(token.url.as_str(), "wss://shared.test/");
    assert!(router
        .with_binding_service(&call, binding(), |_| ())
        .is_none());
    assert!(router.release_binding(&call, id));
    assert!(matches!(
        router.issue_join_token(
            &grant(&router, &call, &alice),
            MediaCapabilities::direct_call_peer()
        ),
        Err(SfuError::BindingUnavailable)
    ));
}

#[test]
fn a_router_without_a_shared_sfu_serves_only_a_tenant_with_its_own_sfu() {
    let dedicated = Arc::new(MutableDedicated::default());
    let router = SfuRouter::new(None, dedicated.clone());
    let call = call("dedicated-only");
    let alice = identity("alice");
    let account = alice.as_jid().to_bare();

    // No SFU anywhere: nothing is served and nothing falls back.
    assert!(!router.serves_calls(&account));
    assert!(matches!(
        router.issue_join_token(
            &grant(&router, &call, &alice),
            MediaCapabilities::direct_call_peer()
        ),
        Err(SfuError::BindingUnavailable)
    ));
    assert!(matches!(
        router.issue_turn_credentials(&alice),
        Err(SfuError::BindingUnavailable)
    ));
    assert!(router.turn_endpoint(&alice).is_none());
    assert!(router.webhook_secret_for_call(&call).is_none());
    assert!(router.teardown_executors().for_call(&call).is_none());

    // The tenant gets its own SFU: its calls and TURN go there.
    dedicated.set(Some(provider(
        "tenant-a.test",
        Arc::new(ListingAdmin::default()),
    )));
    assert!(router.serves_calls(&account));
    let token = router
        .issue_join_token(
            &grant(&router, &call, &alice),
            MediaCapabilities::direct_call_peer(),
        )
        .expect("dedicated SFU mints");
    assert_eq!(token.url.as_str(), "wss://tenant-a.test/");
    assert!(router.issue_turn_credentials(&alice).is_ok());
    assert_eq!(
        router.turn_endpoint(&alice).expect("TURN endpoint").host,
        TurnHost::new("tenant-a.test")
    );
    assert!(router.webhook_secret_for_call(&call).is_some());
    assert!(router.teardown_executors().for_call(&call).is_some());
}

fn grant(sfu: &dyn SfuService, call: &CallId, identity: &Identity) -> MintGrant {
    TenantCallsPolicy::UNRESTRICTED
        .authorize(sfu, "tenant.test", Some("muc.tenant.test"), call, identity)
        .expect("test call admitted")
}

fn identity(localpart: &str) -> Identity {
    Identity::from_jid(
        format!("{localpart}@tenant.test/device")
            .parse()
            .expect("full JID"),
    )
}

fn binding() -> CallBindingId {
    CallBindingId::from_uuid(uuid::Uuid::new_v4())
}

fn provider(host: &str, admin: Arc<ListingAdmin>) -> Arc<TenantSfu> {
    let secret = ApiSecret::from_text(&format!("fake-test-only-secret-32-bytes-long-{host}"))
        .expect("test secret");
    let config = SfuConfig {
        api_key: ApiKey::new(host),
        api_secret: secret.clone(),
        webhook_api_key: None,
        webhook_secret: secret,
        ws_url: WebsocketUrl::try_new(format!("wss://{host}/").parse().expect("test URL"))
            .expect("ws URL"),
        turn_host: TurnHost::new(host),
        turn_tls_port: 443,
        turn_udp_port: 3478,
        turn_shared_secret: TurnSharedSecret::from_text("test-only-turn-secret"),
        token_ttl: Duration::seconds(120),
        turn_ttl: Duration::hours(1),
    };
    Arc::new(TenantSfu::new(Arc::new(LiveKitSfu::with_admin(
        config, admin,
    ))))
}

struct HeldRevocations(watch::Receiver<bool>);

impl RevokedTokenSink for HeldRevocations {
    fn submit(&self, _: RevokedTokenBatch) -> RevokedTokenReceipt {
        RevokedTokenReceipt::pending(self.0.clone())
    }
}

#[derive(Default)]
struct RecordedRevocations(Mutex<Vec<RevokedTokenBatch>>);

impl RevokedTokenSink for RecordedRevocations {
    fn submit(&self, batch: RevokedTokenBatch) -> RevokedTokenReceipt {
        self.0.lock().expect("revocation batches").push(batch);
        RevokedTokenReceipt::unavailable()
    }
}

#[test]
fn a_bound_credential_evicted_from_issuance_history_is_reported() {
    let call = call("revoked-fifo");
    let alice = identity("alice");
    let id = binding();
    let provider = provider("revocation.test", Arc::new(ListingAdmin::default()));
    let service = provider.service.as_ref();
    service.project_call_binding(&call, id);
    let sink = Arc::new(RecordedRevocations::default());
    provider.bind_revoked_token_sink(id, sink.clone());
    let grant = grant(service, &call, &alice);
    let mint = || {
        service
            .issue_join_token(&grant, MediaCapabilities::direct_call_peer())
            .expect("mint")
    };
    let first = mint();
    // The issued-token bucket retains the 16 most recent credentials.
    for _ in 0..16 {
        mint();
    }
    let batches = sink.0.lock().expect("revocation batches");
    assert_eq!(batches.len(), 1);
    assert_eq!(batches[0].binding_id, id);
    assert_eq!(batches[0].tokens[0].jti_hash, JtiHash::of(&first.jti));
}

#[tokio::test(start_paused = true)]
async fn departed_credential_without_local_issuance_waits_for_revocation_commit() {
    let call = call("departed-credential");
    let alice = identity("alice");
    let id = binding();
    let hash = JtiHash::of(&Jti::new());
    let provider = provider("revocation.test", Arc::new(ListingAdmin::default()));
    let router = SfuRouter::new(None, Arc::new(MutableDedicated::default()));
    router
        .install_binding(call.clone(), id, provider.clone())
        .expect("restore durable binding on a fresh SFU");
    let (writer, receipt) = watch::channel(false);
    provider.bind_revoked_token_sink(id, Arc::new(HeldRevocations(receipt)));

    router.stage_departed_credential_revocation(&call, id, &alice, &hash, chrono::Utc::now());
    assert!(
        !router.wait_for_revocation_persistence(&call, &alice).await,
        "a departure without local issuance must wait for its revocation receipt"
    );
    assert!(provider.has_pending_revoked_hash(&call, id, &alice, &hash));
    tokio::spawn(async move {
        tokio::time::sleep(StdDuration::from_secs(1)).await;
        writer.send_replace(true);
    });
    assert!(router.wait_for_revocation_persistence(&call, &alice).await);
}

#[tokio::test(start_paused = true)]
async fn revocation_wait_distinguishes_timeout_commit_and_closed_writer() {
    let call = call("revocation-receipt");
    let alice = identity("alice");
    let id = binding();
    let provider = provider("revocation.test", Arc::new(ListingAdmin::default()));
    let service = provider.service.as_ref();
    service.project_call_binding(&call, id);
    let (writer, receipt) = watch::channel(false);
    let sink = Arc::new(HeldRevocations(receipt));
    provider.bind_revoked_token_sink(id, sink.clone());
    let stage = |identity| {
        let token = service
            .issue_join_token(
                &grant(service, &call, identity),
                MediaCapabilities::direct_call_peer(),
            )
            .expect("mint");
        service.revoke_issued_token(&call, identity, &token.jti);
    };
    stage(&alice);
    assert!(!tokio::time::timeout(
        StdDuration::from_secs(3),
        service.wait_for_revocation_persistence(&call, &alice)
    )
    .await
    .expect("bounded commit wait"));
    writer.send_replace(true);
    assert!(service.wait_for_revocation_persistence(&call, &alice).await);
    writer.send_replace(false);
    let bob = identity("bob");
    stage(&bob);
    drop(writer);
    assert!(!service.wait_for_revocation_persistence(&call, &bob).await);

    service.project_call_binding(&call, binding());
    assert_eq!(
        Arc::strong_count(&sink),
        1,
        "rebinding releases the old writer"
    );
}

#[tokio::test]
async fn bound_call_keeps_original_provider_and_filters_reconciliation_after_replacement() {
    let bound = call("bound");
    let fresh = call("fresh");
    let alice = identity("alice");
    let bob = identity("bob");
    let wrong = identity("wrong-provider");
    let old_admin = Arc::new(ListingAdmin {
        rooms: vec![
            (bound.clone(), alice.clone()),
            (fresh.clone(), wrong.clone()),
        ],
        ..ListingAdmin::default()
    });
    let new_admin = Arc::new(ListingAdmin {
        rooms: vec![(bound.clone(), wrong.clone()), (fresh.clone(), bob.clone())],
        ..ListingAdmin::default()
    });
    let old = provider("old.test", old_admin.clone());
    let new = provider("new.test", new_admin.clone());
    let shared = provider("shared.test", Arc::new(ListingAdmin::default()));
    let dedicated = Arc::new(MutableDedicated::default());
    dedicated.set(Some(old.clone()));
    let router = SfuRouter::new(Some((*shared).clone()), dedicated.clone());
    let executor = router.teardown_executors();
    let id = binding();
    router
        .install_binding(bound.clone(), id, old.clone())
        .expect("install durable binding");
    old_admin
        .bindings
        .lock()
        .expect("binding fixture lock")
        .insert(bound.clone(), id);
    router.register_call_participant(&bound, &alice);
    dedicated.set(Some(new.clone()));

    let issuer = ApiKey::new("old.test");
    let signer = router.webhook_signer(&issuer).expect("draining signer");
    assert!(router.accepts_webhook(&bound, &issuer, &signer));
    assert!(!router.accepts_webhook(&fresh, &issuer, &signer));
    let token = router
        .issue_join_token(
            &grant(&router, &bound, &alice),
            MediaCapabilities::direct_call_peer(),
        )
        .expect("bound mint");
    assert_eq!(token.url.as_str(), "wss://old.test/");
    assert_eq!(
        router
            .issue_join_token(
                &grant(&router, &fresh, &bob),
                MediaCapabilities::direct_call_peer()
            )
            .expect("fresh mint")
            .url
            .as_str(),
        "wss://new.test/"
    );
    assert!(router.has_call_participant(&bound, &alice));
    assert!(!new.service.has_call_participant(&bound, &alice));
    assert_eq!(
        router
            .webhook_secret_for_call(&bound)
            .expect("bound webhook secret")
            .as_bytes(),
        old.webhook_secret().as_bytes()
    );
    assert!(executor
        .for_call(&bound)
        .expect("bound teardown")
        .current_generation(&bound)
        .is_some());
    assert!(executor
        .for_binding(&bound, id)
        .expect("exact teardown")
        .current_generation(&bound)
        .is_some());
    assert!(executor.for_binding(&bound, binding()).is_none());
    assert_eq!(
        router.live_participants(&bound).await,
        Some(vec![alice.clone()])
    );

    router.reconcile_active_calls(Duration::zero()).await;
    assert!(router.has_call_participant(&bound, &alice));
    assert!(router.has_call_participant(&fresh, &bob));
    assert!(!old.service.has_call_participant(&fresh, &wrong));
    assert!(!new.service.has_call_participant(&bound, &wrong));
    assert!(!old_admin
        .probed
        .lock()
        .expect("old fixture lock")
        .contains(&fresh));
    assert!(!new_admin
        .probed
        .lock()
        .expect("new fixture lock")
        .contains(&bound));
    assert_eq!(
        router
            .active_calls()
            .iter()
            .filter(|id| **id == bound)
            .count(),
        1
    );

    // Removal falls back to the shared provider for fresh calls, but the
    // accepted binding still retains its original dedicated provider.
    dedicated.set(None);
    assert_eq!(
        router
            .issue_join_token(
                &grant(&router, &bound, &alice),
                MediaCapabilities::direct_call_peer()
            )
            .expect("bound mint after removal")
            .url
            .as_str(),
        "wss://old.test/"
    );
    assert_eq!(
        router
            .issue_join_token(
                &grant(&router, &fresh, &bob),
                MediaCapabilities::direct_call_peer()
            )
            .expect("unbound mint after removal")
            .url
            .as_str(),
        "wss://shared.test/"
    );

    assert!(router
        .install_binding(bound.clone(), id, old.clone())
        .is_ok());
    assert!(router
        .install_binding(bound.clone(), id, new.clone())
        .is_err());
    assert!(router
        .install_binding(bound.clone(), binding(), new.clone())
        .is_err());
    assert!(!router.release_binding(&bound, binding()));
    assert!(router.release_binding(&bound, id));
    assert!(router.webhook_signer(&issuer).is_none());
    let successor = binding();
    router
        .install_binding(bound.clone(), successor, new)
        .expect("new call incarnation");
    assert!(!router.release_binding(&bound, id));
    assert!(executor.for_binding(&bound, id).is_none());
    assert_eq!(
        router
            .issue_join_token(
                &grant(&router, &bound, &bob),
                MediaCapabilities::direct_call_peer()
            )
            .expect("successor mint")
            .url
            .as_str(),
        "wss://new.test/"
    );
}

#[tokio::test]
async fn unavailable_binding_never_falls_back_and_only_exact_resolution_unblocks_it() {
    let call = call("retained");
    let alice = identity("alice");
    let current = provider("current.test", Arc::new(ListingAdmin::default()));
    let old = provider("old.test", Arc::new(ListingAdmin::default()));
    let shared = provider("shared.test", Arc::new(ListingAdmin::default()));
    let dedicated = Arc::new(MutableDedicated::default());
    dedicated.set(Some(current.clone()));
    let router = SfuRouter::new(Some((*shared).clone()), dedicated);
    let id = binding();
    router
        .install_unavailable_binding(call.clone(), id)
        .expect("reserve unavailable provider");
    assert_eq!(router.binding_id(&call), Some(id));
    assert!(router.bound_sfu(&call, id).is_none());
    assert!(matches!(
        router.issue_join_token(
            &grant(&router, &call, &alice),
            MediaCapabilities::direct_call_peer()
        ),
        Err(SfuError::BindingUnavailable)
    ));
    router.register_call_participant(&call, &alice);
    assert!(!current.service.has_call_participant(&call, &alice));
    assert_eq!(
        router.register_call_participant_observed(&call, &alice, &ObservedCallSids::none()),
        SidObservationDisposition::RoomRotationPending
    );
    assert_eq!(
        router.unregister_call_participant(&call, &alice, None),
        TeardownDisposition::StaleSid
    );
    assert!(router.live_participants(&call).await.is_none());
    assert!(router.webhook_secret_for_call(&call).is_none());
    assert!(router.teardown_executors().for_call(&call).is_none());
    assert!(router.teardown_executors().for_binding(&call, id).is_none());
    assert!(router
        .install_binding(call.clone(), binding(), current)
        .is_err());
    assert!(router.install_binding(call.clone(), id, old).is_ok());
    router
        .install_unavailable_binding(call.clone(), id)
        .expect("repeat unavailable observation");
    assert_eq!(
        router
            .issue_join_token(
                &grant(&router, &call, &alice),
                MediaCapabilities::direct_call_peer()
            )
            .expect("restored binding")
            .url
            .as_str(),
        "wss://old.test/"
    );
}

#[tokio::test]
async fn an_absent_participant_expectation_cannot_publish_into_a_new_binding() {
    let room = call("reused");
    let alice = identity("alice");
    let sfu = provider("same-provider.test", Arc::new(ListingAdmin::default()));
    let dedicated = Arc::new(MutableDedicated::default());
    dedicated.set(Some(sfu.clone()));
    let router = SfuRouter::new(Some((*sfu).clone()), dedicated);
    let first = binding();
    router
        .install_binding(room.clone(), first, sfu.clone())
        .expect("first binding");
    let stale = router
        .prepare_participant_registration(&room, &alice)
        .await
        .expect("prepare first binding");
    assert!(router.release_binding(&room, first));
    router
        .install_binding(room.clone(), binding(), sfu)
        .expect("successor binding on same provider");

    let session = SessionBinding::try_new("new-session").expect("session ID");
    let occupant = OccupancySessionGeneration::mint();
    assert!(router
        .issue_join_token_with_session(
            &grant(&router, &room, &alice),
            MediaCapabilities::direct_call_peer(),
            SessionPublication {
                session: &session,
                occupant,
                expected: stale,
            },
        )
        .expect("stale expected binding fails without minting")
        .is_none());
    assert!(!router.has_call_participant(&room, &alice));

    let fresh = router
        .participant_registration_expectation(&room, &alice)
        .expect("fresh registration context");
    assert!(router
        .issue_join_token_with_session(
            &grant(&router, &room, &alice),
            MediaCapabilities::direct_call_peer(),
            SessionPublication {
                session: &session,
                occupant,
                expected: fresh,
            },
        )
        .expect("fresh binding")
        .is_some());
    assert_eq!(
        router.rollback_participant_registration(&room, &alice, stale),
        SessionScopedTeardown::SessionMismatch
    );
    assert!(router.has_call_participant(&room, &alice));
}
