//! Durable binding authority and its synchronous SFU-routing projection.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;

use jid::BareJid;
use waddle_broker_core::identity::TenantId;
use waddle_server::audit_trail::{
    AccountSubject, AuditActor, AuditResult, AuditService, AuditTrailStore, AuthorizedParticipant,
    CallAuditEvent, CallEndReason, CallParticipant, ParticipantLeaveReason, ParticipantObservation,
    RoomOccupant, SfuId,
};
use waddle_server::call_binding::{
    BindingEndReason, CallBinding, CallBindingError, ProviderDescriptor,
};
use waddle_server::call_binding_authority::{
    CallBindingAuthority, CallBindingAuthorityError, TokenAdmissions,
};
use waddle_server::call_teardown_outbox::{
    CallTeardownIntentId, CallTeardownLastError, CallTeardownOutboxStore, CallTeardownStatus,
};
use waddle_server::call_waiting_room::{AccountStanding, AdmissionGate, AdmissionRequest};
use waddle_server::db::Database;
use waddle_sfu::{
    AdminCallSite, ApiKey, ApiSecret, CallBindingId, CallId, CallRoomOwner, CallTeardownIntentLite,
    CallsDenial, DedicatedSfus, Identity, ListedRoom, ListedRoomName, LiveKitAdmin, LiveKitSfu,
    LiveParticipant, MediaCapabilities, ObservedCallSids, ParticipantRemovalCause, ParticipantSid,
    RoomOccupancy, RoomSid, SfuConfig, SfuError, SfuRouter, SfuService, TeardownExecution,
    TeardownTargetLite, TenantSfu, TurnHost, TurnSharedSecret, UnboundOccupantPolicy, WebsocketUrl,
};

use waddle_xmpp::xep::xep0421::OccupantId;

struct NoDedicated;

impl DedicatedSfus for NoDedicated {
    fn for_room(&self, _: Option<&CallRoomOwner>) -> Option<Arc<TenantSfu>> {
        None
    }
    fn for_account(&self, _: &BareJid) -> Option<Arc<TenantSfu>> {
        None
    }
    fn all(&self) -> Vec<Arc<TenantSfu>> {
        Vec::new()
    }
}

fn provider_config(endpoint: &str) -> SfuConfig {
    SfuConfig {
        api_key: ApiKey::new("api-key"),
        api_secret: ApiSecret::from_text("test-only-api-secret-at-least-32-bytes").expect("secret"),
        webhook_api_key: None,
        webhook_secret: ApiSecret::from_text("test-only-webhook-secret-at-least-32-bytes")
            .expect("secret"),
        ws_url: WebsocketUrl::try_new(endpoint.parse().expect("url")).expect("endpoint"),
        turn_host: TurnHost::new("turn.example"),
        turn_tls_port: 443,
        turn_udp_port: 3478,
        turn_shared_secret: TurnSharedSecret::from_text("test-turn"),
        token_ttl: chrono::Duration::seconds(60),
        turn_ttl: chrono::Duration::seconds(60),
    }
}

fn provider(endpoint: &str) -> (ProviderDescriptor, Arc<TenantSfu>) {
    let config = provider_config(endpoint);
    let descriptor =
        ProviderDescriptor::shared(config.ws_url.clone(), &config.api_key).expect("descriptor");
    let service = Arc::new(TenantSfu::new(Arc::new(
        LiveKitSfu::try_new(config).expect("sfu"),
    )));
    (descriptor, service)
}

type AdminFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, SfuError>> + Send + 'a>>;

struct DrainAdmin {
    state: Mutex<DrainAdminState>,
    delete_gate: Mutex<Option<Arc<DeleteGate>>>,
    failed_remove_gate: Mutex<Option<Arc<DeleteGate>>>,
}

#[derive(Default)]
struct DeleteGate {
    entered: Notify,
    release: Notify,
}

struct DrainAdminState {
    room: Option<CallId>,
    attempts: usize,
    remove_attempts: usize,
    fail_next: bool,
    binding_id: Option<CallBindingId>,
    participant_sid: Option<ParticipantSid>,
    occupancy_reads: usize,
    room_reads: usize,
}

impl DrainAdmin {
    fn new(room: CallId, fail_next: bool) -> Self {
        Self {
            state: Mutex::new(DrainAdminState {
                room: Some(room),
                attempts: 0,
                remove_attempts: 0,
                fail_next,
                binding_id: None,
                participant_sid: None,
                occupancy_reads: 0,
                room_reads: 0,
            }),
            delete_gate: Mutex::new(None),
            failed_remove_gate: Mutex::new(None),
        }
    }

    fn pause_next_delete(&self) -> Arc<DeleteGate> {
        let gate = Arc::new(DeleteGate::default());
        *self.delete_gate.lock().expect("delete gate") = Some(gate.clone());
        gate
    }

    fn pause_next_failed_remove(&self) -> Arc<DeleteGate> {
        let gate = Arc::new(DeleteGate::default());
        *self.failed_remove_gate.lock().expect("remove gate") = Some(gate.clone());
        gate
    }

    fn attempts(&self) -> usize {
        self.state.lock().expect("admin state").attempts
    }

    fn remove_attempts(&self) -> usize {
        self.state.lock().expect("admin state").remove_attempts
    }

    fn attribute_to(&self, id: CallBindingId) {
        self.state.lock().expect("admin state").binding_id = Some(id);
    }

    fn disappear(&self) {
        self.state.lock().expect("admin state").room = None;
    }

    fn set_participant_sid(&self, sid: ParticipantSid) {
        self.state.lock().expect("admin state").participant_sid = Some(sid);
    }

    fn provider_reads(&self) -> (usize, usize) {
        let state = self.state.lock().expect("admin state");
        (state.room_reads, state.occupancy_reads)
    }

    fn participant_departed(&self) {
        let mut state = self.state.lock().expect("admin state");
        state.binding_id = None;
        state.participant_sid = None;
    }
}

impl LiveKitAdmin for DrainAdmin {
    fn list_rooms(&self, _site: AdminCallSite) -> AdminFuture<'_, Vec<ListedRoom>> {
        Box::pin(async {
            let mut state = self.state.lock().expect("admin state");
            state.room_reads += 1;
            Ok(state
                .room
                .iter()
                .map(|room| ListedRoom {
                    name: ListedRoomName::Waddle(room.clone()),
                    sid: Some(RoomSid::try_new("room-sid").expect("sid")),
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
        Box::pin(async move {
            self.state.lock().expect("admin state").remove_attempts += 1;
            let gate = self.failed_remove_gate.lock().expect("remove gate").take();
            if let Some(gate) = gate {
                gate.entered.notify_one();
                gate.release.notified().await;
                return Err(SfuError::AdminCallFailed {
                    status: 503,
                    body: "temporary removal outage".to_owned(),
                });
            }
            Ok(())
        })
    }

    fn delete_room<'a>(&'a self, _site: AdminCallSite, room: &'a CallId) -> AdminFuture<'a, ()> {
        Box::pin(async move {
            let gate = self.delete_gate.lock().expect("delete gate").take();
            if let Some(gate) = gate {
                gate.entered.notify_one();
                gate.release.notified().await;
            }
            let mut state = self.state.lock().expect("admin state");
            state.attempts += 1;
            if std::mem::take(&mut state.fail_next) {
                return Err(SfuError::AdminCallFailed {
                    status: 503,
                    body: "temporary outage".to_owned(),
                });
            }
            if state.room.as_ref() == Some(room) {
                state.room = None;
            }
            Ok(())
        })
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
            let mut state = self.state.lock().expect("admin state");
            state.occupancy_reads += 1;
            let present = state.room.as_ref() == Some(room);
            let waddle = if present && state.binding_id.is_some() {
                vec![LiveParticipant {
                    jti_hash: None,
                    identity: Identity::from_jid("alice@example.test/device".parse().expect("jid")),
                    participant_sid: state.participant_sid.clone(),
                    media_generation: None,
                    binding_id: state.binding_id,
                    media_access: None,
                }]
            } else {
                Vec::new()
            };
            let snapshot = RoomOccupancy {
                waddle,
                foreign: if present && state.binding_id.is_none() {
                    1
                } else {
                    0
                },
            };
            Ok(snapshot)
        })
    }
}

fn provider_with_admin(
    endpoint: &str,
    admin: Arc<DrainAdmin>,
) -> (ProviderDescriptor, Arc<TenantSfu>) {
    let config = provider_config(endpoint);
    let descriptor =
        ProviderDescriptor::shared(config.ws_url.clone(), &config.api_key).expect("descriptor");
    let service = Arc::new(TenantSfu::new(Arc::new(LiveKitSfu::with_admin(
        config, admin,
    ))));
    (descriptor, service)
}

fn call(room: &str) -> CallId {
    CallId::try_new(room).expect("room")
}

fn authority(db: Database, router: Arc<SfuRouter>) -> CallBindingAuthority {
    CallBindingAuthority::new(
        db,
        router,
        "example.test".parse().expect("domain"),
        Some("muc.example.test".parse().expect("muc")),
    )
}

// Most pre-existing tests isolate the binding and provider routing seam;
// furnish an explicit service actor only for their synthetic admissions.
trait FixtureBind {
    async fn bind_authorized(
        &self,
        call_id: &CallId,
        now_ms: i64,
    ) -> Result<CallBinding, CallBindingAuthorityError>;
    async fn bind_authorized_for_participants(
        &self,
        call_id: &CallId,
        now_ms: i64,
        identities: &[Identity],
    ) -> Result<CallBinding, CallBindingAuthorityError>;
}

impl FixtureBind for CallBindingAuthority {
    async fn bind_authorized(
        &self,
        call_id: &CallId,
        now_ms: i64,
    ) -> Result<CallBinding, CallBindingAuthorityError> {
        self.bind_authorized_for_participants(call_id, now_ms, &[])
            .await
    }

    async fn bind_authorized_for_participants(
        &self,
        call_id: &CallId,
        now_ms: i64,
        identities: &[Identity],
    ) -> Result<CallBinding, CallBindingAuthorityError> {
        self.bind_authorized_with_actor(
            call_id,
            now_ms,
            fixture_admission(call_id, identities),
            &AuditActor::Service(AuditService::SignalingCleanup),
            None,
        )
        .await
    }
}

async fn persist_intent(db: &Database, intent: &CallTeardownIntentLite) -> CallTeardownIntentId {
    CallTeardownOutboxStore::try_new(db.clone())
        .await
        .expect("outbox")
        .enqueue(intent.clone().into())
        .await
        .expect("durable intent")
}

async fn provider_retry_after(db: &Database, binding: CallBindingId) -> i64 {
    let conn = db.guard().await.expect("db");
    let mut rows = conn
        .query(
            "SELECT provider_retry_after_ms FROM call_sfu_bindings WHERE binding_id=?",
            waddle_server::db_params![binding.to_string()],
        )
        .await
        .expect("retry clock");
    rows.next()
        .await
        .expect("row")
        .expect("binding")
        .get(0)
        .expect("retry clock")
}

// These authority tests isolate the durable/route seam from MUC actor
// delivery. Completing the queued actor work permits name reuse.
async fn finish_terminal_cleanup(db: &Database, id: CallBindingId) {
    let conn = db.guard().await.expect("db guard");
    conn.execute(
        "UPDATE call_teardown_outbox SET status='done' WHERE binding_id=? AND action='muji_room_sweep'",
        waddle_server::db_params![id.to_string()],
    ).await.expect("terminal actor cleanup completed");
}

fn visitor_starter() -> AuditActor {
    AuditActor::Participant(CallParticipant::Visitor(AccountSubject {
        account: "bob@visitor.test".parse().expect("visitor"),
        tenant: TenantId::parse("visitor.test").expect("tenant"),
        room_occupant: Some(RoomOccupant {
            room: "room@muc.example.test".parse().expect("room"),
            occupant_id: OccupantId::new("visitor-room-identity"),
        }),
    }))
}

#[tokio::test]
async fn a_bound_call_records_its_starter_and_exact_end_once_in_the_owners_trail() {
    let db = Database::in_memory("binding-audit-owner")
        .await
        .expect("db");
    let visitor_db = Database::in_memory("binding-audit-visitor")
        .await
        .expect("visitor db");
    let (descriptor, service) = provider("wss://old.example.test/");
    let router = Arc::new(SfuRouter::new(
        Some((*service).clone()),
        Arc::new(NoDedicated),
    ));
    let authority = authority(db.clone(), Arc::clone(&router));
    authority
        .select_current(Some((&descriptor, service)), 10, 50)
        .await
        .expect("select provider");
    let room = call("room@muc.example.test");
    let starter = visitor_starter();
    let identity = Identity::from_jid("bob@visitor.test/device".parse().expect("jid"));
    let binding = authority
        .bind_authorized_with_actor(
            &room,
            11,
            fixture_admission(&room, std::slice::from_ref(&identity)),
            &starter,
            None,
        )
        .await
        .expect("start");
    assert_eq!(
        authority
            .bind_authorized_with_actor(
                &room,
                12,
                fixture_admission(&room, &[identity]),
                &starter,
                None
            )
            .await
            .expect("same incumbent")
            .id,
        binding.id
    );
    assert!(authority
        .end_confirmed(&binding, 20, BindingEndReason::SfuFailed)
        .await
        .expect("end"));
    assert!(!authority
        .end_confirmed(&binding, 21, BindingEndReason::SfuFailed)
        .await
        .expect("late end"));

    let records = AuditTrailStore::new(db)
        .read_call_lifecycle(10)
        .await
        .expect("owner audit");
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].binding_id(), Some(binding.id));
    assert_eq!(records[1].binding_id(), Some(binding.id));
    assert_eq!(
        records[1].event(),
        &CallAuditEvent::Started {
            actor: starter,
            sfu: SfuId::from_uuid(binding.provider_id.as_uuid()),
            result: AuditResult::Succeeded,
        }
    );
    assert_eq!(
        records[0].event(),
        &CallAuditEvent::Ended {
            actor: AuditActor::Service(AuditService::SfuReconciliation),
            sfu: SfuId::from_uuid(binding.provider_id.as_uuid()),
            reason: CallEndReason::SfuFailed,
            result: AuditResult::Succeeded,
        }
    );
    assert!(AuditTrailStore::new(visitor_db)
        .read_call_lifecycle(10)
        .await
        .expect("visitor audit")
        .is_empty());
    assert_eq!(router.binding_id(&room), None);
}

#[tokio::test]
async fn audit_append_failure_rolls_back_binding_admission_and_terminal_cas() {
    let db = Database::in_memory("binding-audit-rollback")
        .await
        .expect("db");
    let (descriptor, service) = provider("wss://old.example.test/");
    let router = Arc::new(SfuRouter::new(
        Some((*service).clone()),
        Arc::new(NoDedicated),
    ));
    let authority = authority(db.clone(), Arc::clone(&router));
    authority
        .select_current(Some((&descriptor, service)), 10, 50)
        .await
        .expect("select provider");
    let room = call("room@muc.example.test");
    let starter = visitor_starter();
    let identity = Identity::from_jid("bob@visitor.test/device".parse().expect("jid"));
    db.guard().await.expect("guard")
        .execute(
            "CREATE TRIGGER fail_audit_append BEFORE INSERT ON audit_records BEGIN SELECT RAISE(ABORT, 'test audit append failed'); END",
            (),
        )
        .await.expect("failure trigger");
    assert!(authority
        .bind_authorized_with_actor(
            &room,
            11,
            fixture_admission(&room, std::slice::from_ref(&identity)),
            &starter,
            None
        )
        .await
        .is_err());
    assert!(authority
        .resolve_existing(&room)
        .await
        .expect("read")
        .is_none());
    assert_eq!(router.binding_id(&room), None);
    db.guard()
        .await
        .expect("guard")
        .execute("DROP TRIGGER fail_audit_append", ())
        .await
        .expect("restore audit");
    let binding = authority
        .bind_authorized_with_actor(
            &room,
            12,
            fixture_admission(&room, &[identity]),
            &starter,
            None,
        )
        .await
        .expect("successful retry");

    db.guard().await.expect("guard")
        .execute(
            "CREATE TRIGGER fail_audit_append BEFORE INSERT ON audit_records BEGIN SELECT RAISE(ABORT, 'test audit append failed'); END",
            (),
        )
        .await.expect("failure trigger");
    assert!(authority
        .end_confirmed(&binding, 20, BindingEndReason::Completed)
        .await
        .is_err());
    assert_eq!(
        authority
            .binding(&room, binding.id)
            .await
            .expect("read binding")
            .expect("binding"),
        binding
    );
    assert_eq!(router.binding_id(&room), Some(binding.id));
    assert_eq!(
        AuditTrailStore::new(db.clone())
            .read_call_lifecycle(10)
            .await
            .expect("read audit")
            .len(),
        1
    );
    db.guard()
        .await
        .expect("guard")
        .execute("DROP TRIGGER fail_audit_append", ())
        .await
        .expect("restore audit");
    assert!(authority
        .end_confirmed(&binding, 21, BindingEndReason::Completed)
        .await
        .expect("successful retry"));
    assert_eq!(
        AuditTrailStore::new(db)
            .read_call_lifecycle(10)
            .await
            .expect("read audit")
            .len(),
        2
    );
}

fn alice_direct_admission() -> AuthorizedParticipant {
    AuthorizedParticipant {
        identity: Identity::from_jid("alice@example.test/device".parse().expect("jid")),
        generation: None,
        subject: CallParticipant::Member(AccountSubject {
            account: "alice@example.test".parse().expect("account"),
            tenant: TenantId::parse("example.test").expect("tenant"),
            room_occupant: None,
        }),
        media_access: waddle_sfu::MediaAccess::Publisher,
    }
}

#[tokio::test]
async fn reconciliation_recovers_missed_participant_events_from_the_exact_provider_snapshot() {
    let db = Database::in_memory("binding-audit-reconcile")
        .await
        .expect("db");
    let room = call("alice@example.test::direct-session");
    let admin = Arc::new(DrainAdmin::new(room.clone(), false));
    let (descriptor, service) =
        provider_with_admin("wss://provider.example.test/", Arc::clone(&admin));
    let authority = authority(
        db.clone(),
        Arc::new(SfuRouter::new(
            Some((*service).clone()),
            Arc::new(NoDedicated),
        )),
    );
    authority
        .select_current(Some((&descriptor, service)), 10, 50)
        .await
        .expect("select provider");
    let admission = alice_direct_admission();
    let starter = AuditActor::Participant(admission.subject.clone());
    let binding = authority
        .bind_authorized_with_actor(
            &room,
            11,
            fixture_admission(&room, std::slice::from_ref(&admission.identity)),
            &starter,
            None,
        )
        .await
        .expect("start");
    let store = AuditTrailStore::new(db);
    let mut invalid = admission.clone();
    invalid.identity = Identity::from_jid("other@example.test/device".parse().expect("jid"));
    assert!(authority
        .publish_for_participants_with_subjects(
            &room,
            binding.id,
            12,
            fixture_admission(&room, std::slice::from_ref(&admission.identity)),
            &[invalid],
            || -> Option<()> {
                panic!("invalid audit admission must not mutate the registry");
            },
        )
        .await
        .is_err());
    assert!(authority
        .publish_for_participants_with_subjects(
            &room,
            binding.id,
            12,
            fixture_admission(&room, std::slice::from_ref(&admission.identity)),
            std::slice::from_ref(&admission),
            || None::<()>,
        )
        .await
        .expect("refused held publication")
        .is_none());
    authority
        .publish_for_participants_with_subjects(
            &room,
            binding.id,
            12,
            fixture_admission(&room, std::slice::from_ref(&admission.identity)),
            std::slice::from_ref(&admission),
            || Some(()),
        )
        .await
        .expect("publish")
        .expect("publication");
    assert_eq!(store.read_call_lifecycle(10).await.expect("audit").len(), 1);
    admin.attribute_to(binding.id);
    admin.set_participant_sid(ParticipantSid::try_new("participant-sid").expect("participant SID"));
    assert_eq!(
        authority
            .reconcile_media_bindings(13)
            .await
            .expect("learn room + join")
            .observed,
        1
    );
    authority
        .reconcile_media_bindings(14)
        .await
        .expect("repeat observation");
    let records = store.read_call_lifecycle(10).await.expect("audit");
    assert_eq!(records.len(), 2);
    assert_eq!(
        records[0].event(),
        &CallAuditEvent::ParticipantJoined {
            actor: AuditActor::Service(AuditService::SfuReconciliation),
            subject: admission.subject.clone(),
            media_access: Some(waddle_sfu::MediaAccess::Publisher),
            result: AuditResult::Succeeded,
        }
    );
    admin.participant_departed();
    authority
        .reconcile_media_bindings(30_014)
        .await
        .expect("recover leave");
    let records = store.read_call_lifecycle(10).await.expect("audit");
    assert_eq!(records.len(), 3);
    assert_eq!(
        records[0].event(),
        &CallAuditEvent::ParticipantLeft {
            actor: AuditActor::Service(AuditService::SfuReconciliation),
            sfu: SfuId::from_uuid(binding.provider_id.as_uuid()),
            subject: admission.subject,
            reason: ParticipantLeaveReason::Left,
            result: AuditResult::Succeeded,
        }
    );
    admin.disappear();
    assert_eq!(
        authority
            .reconcile_media_bindings(30_015)
            .await
            .expect("recover end")
            .ended,
        1
    );
    let records = store.read_call_lifecycle(10).await.expect("audit");
    assert_eq!(records.len(), 4);
    assert_eq!(records[0].binding_id(), Some(binding.id));
    assert!(matches!(
        records[0].event(),
        CallAuditEvent::Ended {
            reason: CallEndReason::LastParticipantLeft,
            ..
        }
    ));
}

#[tokio::test]
async fn accepted_leave_only_proves_the_room_and_cross_replica_join_fences_terminal_absence() {
    let db = Database::in_memory("binding-audit-terminal-race")
        .await
        .expect("db");
    let room = call("alice@example.test::direct-session");
    let (descriptor, service) = provider("wss://provider.example.test/");
    let router = Arc::new(SfuRouter::new(
        Some((*service).clone()),
        Arc::new(NoDedicated),
    ));
    let owner = authority(db.clone(), Arc::clone(&router));
    let replica = authority(
        db.clone(),
        Arc::new(SfuRouter::new(
            Some((*service).clone()),
            Arc::new(NoDedicated),
        )),
    );
    owner
        .select_current(Some((&descriptor, Arc::clone(&service))), 10, 50)
        .await
        .expect("select");
    let admission = alice_direct_admission();
    let binding = owner
        .bind_authorized_with_actor(
            &room,
            11,
            fixture_admission(&room, std::slice::from_ref(&admission.identity)),
            &AuditActor::Participant(admission.subject.clone()),
            None,
        )
        .await
        .expect("start");
    owner
        .publish_for_participants_with_subjects(
            &room,
            binding.id,
            12,
            fixture_admission(&room, std::slice::from_ref(&admission.identity)),
            std::slice::from_ref(&admission),
            || Some(()),
        )
        .await
        .expect("publish")
        .expect("publication");
    replica
        .recover(|_| Some(Arc::clone(&service)))
        .await
        .expect("replica recover");
    let room_sid = RoomSid::try_new("room-sid").expect("room SID");
    let departure = ObservedCallSids {
        binding_id: Some(binding.id),
        room_sid: Some(room_sid.clone()),
        participant_sid: Some(ParticipantSid::try_new("left-sid").expect("participant SID")),
        media_generation: None,
        observed_event_at: chrono::DateTime::from_timestamp_millis(10_000),
    };
    assert_eq!(
        replica
            .observe_participant_left(
                &room,
                binding.id,
                &admission.identity,
                &departure,
                10_001,
                ParticipantLeaveReason::Left,
            )
            .await
            .expect("leave without join"),
        ParticipantObservation::Applied
    );
    let current = owner
        .binding(&room, binding.id)
        .await
        .expect("read binding")
        .expect("binding");
    assert_eq!(current.observed_room_sid.as_ref(), Some(&room_sid));
    let before = owner
        .participant_snapshot_for_call(&room, binding.id)
        .await
        .expect("pre-probe snapshot")
        .expect("binding");
    let rejoin = ObservedCallSids {
        participant_sid: Some(ParticipantSid::try_new("new-sid").expect("new SID")),
        observed_event_at: chrono::DateTime::from_timestamp_millis(20_000),
        ..departure.clone()
    };
    assert_eq!(
        replica
            .observe_join_without_credential(
                &room,
                binding.id,
                &admission.identity,
                &rejoin,
                20_001,
            )
            .await
            .expect("racing join"),
        ParticipantObservation::Applied
    );
    assert!(!owner
        .end_observed_room_with_snapshot(
            &room,
            binding.id,
            &room_sid,
            current.last_admitted_at_ms,
            20_002,
            &before,
        )
        .await
        .expect("stale absence must not terminate newer media"));
    assert!(owner
        .binding(&room, binding.id)
        .await
        .expect("read")
        .expect("binding")
        .end
        .is_none());
    assert_eq!(router.binding_id(&room), Some(binding.id));
    let records = AuditTrailStore::new(db)
        .read_call_lifecycle(10)
        .await
        .expect("audit");
    assert_eq!(records.len(), 3);
    assert!(matches!(
        records[0].event(),
        CallAuditEvent::ParticipantJoined { .. }
    ));
    assert!(matches!(
        records[1].event(),
        CallAuditEvent::ParticipantLeft {
            reason: ParticipantLeaveReason::Left,
            ..
        }
    ));
}

/// #1585: the transaction that releases a confirmed grant update also
/// records the change, once, and only for a participant in the call.
#[tokio::test]
async fn a_confirmed_voice_grant_is_recorded_when_its_operation_settles() {
    use waddle_sfu::MediaAccess;
    use waddle_xmpp_core::types::Voice;

    let db = Database::in_memory("binding-audit-media-access")
        .await
        .expect("db");
    let room = call("townhall@muc.example.test");
    let admin = Arc::new(DrainAdmin::new(room.clone(), false));
    let (descriptor, service) =
        provider_with_admin("wss://provider.example.test/", Arc::clone(&admin));
    let owner = authority(
        db.clone(),
        Arc::new(SfuRouter::new(
            Some((*service).clone()),
            Arc::new(NoDedicated),
        )),
    );
    owner
        .select_current(Some((&descriptor, service)), 10, 50)
        .await
        .expect("select");
    // A visitor of a moderated room: admitted to watch and listen.
    let mut admission = member("vera@example.test", Some("townhall@muc.example.test"));
    admission.media_access = MediaAccess::Viewer;
    let binding = owner
        .bind_authorized_with_actor(
            &room,
            11,
            fixture_admission(&room, std::slice::from_ref(&admission.identity)),
            &AuditActor::Participant(admission.subject.clone()),
            None,
        )
        .await
        .expect("start");
    owner
        .publish_for_participants_with_subjects(
            &room,
            binding.id,
            12,
            fixture_admission(&room, std::slice::from_ref(&admission.identity)),
            std::slice::from_ref(&admission),
            || Some(()),
        )
        .await
        .expect("publish")
        .expect("publication");
    admin.attribute_to(binding.id);
    let intent = CallTeardownIntentLite {
        call_id: room.clone(),
        binding_id: Some(binding.id),
        target: TeardownTargetLite::Participant {
            identity: admission.identity.clone(),
            participant_sid: None,
        },
        generation: None,
        room_sid: None,
        occupant_session: None,
        unbound_occupant: UnboundOccupantPolicy::Keep,
        session: None,
    };
    let intent_id = persist_intent(&db, &intent).await;
    let store = AuditTrailStore::new(db.clone());
    let try_grant = |voice| {
        let (owner, intent, intent_id) = (&owner, &intent, &intent_id);
        async move {
            owner
                .execute_grant_for_intent(
                    intent,
                    intent_id,
                    MediaCapabilities::from_muc_voice(voice),
                )
                .await
        }
    };
    let grant = |voice| async move { try_grant(voice).await.expect("grant") };
    let media_access = |records: &[waddle_server::audit_trail::AuditRecord]| -> Vec<_> {
        records
            .iter()
            .rev()
            .filter_map(|record| match record.event() {
                CallAuditEvent::ParticipantJoined {
                    media_access: Some(media_access),
                    ..
                } => Some(("joined", *media_access)),
                CallAuditEvent::ParticipantMediaAccessChanged {
                    actor: AuditActor::Service(AuditService::RoomVoice),
                    subject,
                    media_access,
                    result: AuditResult::Succeeded,
                } if subject == &admission.subject => Some(("changed", *media_access)),
                _ => None,
            })
            .collect()
    };

    // Voice granted before the join: nothing to record yet, but the join
    // that follows is a publisher's.
    assert_eq!(grant(Voice::Voiced).await, TeardownExecution::Executed);
    assert!(media_access(&store.read_call_lifecycle(10).await.expect("audit")).is_empty());
    let evidence = ObservedCallSids {
        binding_id: Some(binding.id),
        room_sid: Some(RoomSid::try_new("room-sid").expect("room SID")),
        participant_sid: Some(ParticipantSid::try_new("participant-sid").expect("SID")),
        media_generation: None,
        observed_event_at: None,
    };
    assert_eq!(
        owner
            .observe_join_without_credential(&room, binding.id, &admission.identity, &evidence, 13)
            .await
            .expect("join"),
        ParticipantObservation::Applied
    );

    // Revoked during the call, confirmed twice by the drain, then granted.
    assert_eq!(grant(Voice::Muted).await, TeardownExecution::Executed);
    assert_eq!(grant(Voice::Muted).await, TeardownExecution::Executed);
    assert_eq!(grant(Voice::Voiced).await, TeardownExecution::Executed);
    assert_eq!(
        media_access(&store.read_call_lifecycle(10).await.expect("audit")),
        [
            ("joined", MediaAccess::Publisher),
            ("changed", MediaAccess::Viewer),
            ("changed", MediaAccess::Publisher),
        ]
    );

    // The SFU confirms a revoke but the trail cannot record it. The
    // operation's claim is released, not held until its lease expires, and
    // the error keeps the obligation queued so the recheck confirms the
    // idempotent grant again and records the change then.
    let conn = db.guard().await.expect("guard");
    conn.execute(
        "CREATE TRIGGER fail_media_access_audit BEFORE INSERT ON audit_records BEGIN SELECT RAISE(ABORT, 'fixture audit writer unavailable'); END",
        (),
    )
    .await
    .expect("fixture audit failure");
    drop(conn);
    assert!(
        try_grant(Voice::Muted).await.is_err(),
        "a change the trail could not record must be retried"
    );
    let conn = db.guard().await.expect("guard");
    let mut rows = conn
        .query(
            "SELECT provider_operation_token IS NULL FROM call_sfu_bindings WHERE binding_id=?",
            waddle_server::db_params![binding.id.to_string()],
        )
        .await
        .expect("provider claim");
    let released: i64 = rows
        .next()
        .await
        .expect("row")
        .expect("binding")
        .get(0)
        .expect("claim column");
    assert_eq!(released, 1, "a failed settlement must release the claim");
    drop(rows);
    conn.execute("DROP TRIGGER fail_media_access_audit", ())
        .await
        .expect("restore audit writer");
    drop(conn);
    assert_eq!(grant(Voice::Muted).await, TeardownExecution::Executed);
    assert_eq!(
        media_access(&store.read_call_lifecycle(10).await.expect("audit")),
        [
            ("joined", MediaAccess::Publisher),
            ("changed", MediaAccess::Viewer),
            ("changed", MediaAccess::Publisher),
            ("changed", MediaAccess::Viewer),
        ]
    );
}

#[tokio::test]
async fn missing_audit_sid_does_not_gate_bound_removal_or_add_provider_reads() {
    let db = Database::in_memory("binding-audit-optional-evidence")
        .await
        .expect("db");
    let room = call("alice@example.test::direct-session");
    let admin = Arc::new(DrainAdmin::new(room.clone(), false));
    let (descriptor, service) =
        provider_with_admin("wss://provider.example.test/", Arc::clone(&admin));
    let owner = authority(
        db.clone(),
        Arc::new(SfuRouter::new(
            Some((*service).clone()),
            Arc::new(NoDedicated),
        )),
    );
    owner
        .select_current(Some((&descriptor, service)), 10, 50)
        .await
        .expect("select");
    let admission = alice_direct_admission();
    let binding = owner
        .bind_authorized_with_actor(
            &room,
            11,
            fixture_admission(&room, std::slice::from_ref(&admission.identity)),
            &AuditActor::Participant(admission.subject.clone()),
            None,
        )
        .await
        .expect("start");
    owner
        .publish_for_participants_with_subjects(
            &room,
            binding.id,
            12,
            fixture_admission(&room, std::slice::from_ref(&admission.identity)),
            std::slice::from_ref(&admission),
            || Some(()),
        )
        .await
        .expect("publish")
        .expect("publication");
    let room_sid = RoomSid::try_new("room-sid").expect("room SID");
    let participant_sid = ParticipantSid::try_new("participant-sid").expect("participant SID");
    let evidence = ObservedCallSids {
        binding_id: Some(binding.id),
        room_sid: Some(room_sid),
        participant_sid: Some(participant_sid.clone()),
        media_generation: None,
        observed_event_at: None,
    };
    assert_eq!(
        owner
            .observe_join_without_credential(&room, binding.id, &admission.identity, &evidence, 13,)
            .await
            .expect("join"),
        ParticipantObservation::Applied
    );
    admin.attribute_to(binding.id);
    let intent = CallTeardownIntentLite {
        call_id: room.clone(),
        binding_id: Some(binding.id),
        target: TeardownTargetLite::RemovedParticipant {
            identity: admission.identity.clone(),
            participant_sid: None,
            cause: ParticipantRemovalCause::Moderation,
        },
        generation: None,
        room_sid: None,
        occupant_session: None,
        unbound_occupant: UnboundOccupantPolicy::Keep,
        session: None,
    };
    let intent_id = persist_intent(&db, &intent).await;

    // The original guarded operation requires binding attribution, not an
    // optional audit SID. Missing SID evidence must not defer enforcement.
    let before = admin.provider_reads();
    assert_eq!(
        owner
            .execute_removal_for_intent(&intent, &intent_id)
            .await
            .expect("remove"),
        TeardownExecution::Executed
    );
    assert_eq!(admin.remove_attempts(), 1);
    assert_eq!(admin.provider_reads(), (before.0, before.1 + 1));
    let store = AuditTrailStore::new(db);
    assert_eq!(store.read_call_lifecycle(10).await.expect("audit").len(), 2);

    // Once the already-observed exact SID is available from the existing
    // occupancy read, optional attribution can resolve its durable subject.
    admin.set_participant_sid(participant_sid);
    assert_eq!(
        owner
            .execute_removal_for_intent(&intent, &intent_id)
            .await
            .expect("remove with evidence"),
        TeardownExecution::Executed
    );
    assert_eq!(admin.remove_attempts(), 2);
    assert_eq!(admin.provider_reads(), (before.0, before.1 + 2));
    let records = store.read_call_lifecycle(10).await.expect("audit");
    assert_eq!(records.len(), 3);
    assert!(records.iter().any(|record| matches!(record.event(),
        CallAuditEvent::ParticipantLeft { subject, reason: ParticipantLeaveReason::RemovedByModeration, .. } if subject == &admission.subject
    )));
}

#[tokio::test]
async fn optional_audit_finish_failure_does_not_quarantine_confirmed_provider_operation() {
    let db = Database::in_memory("binding-audit-optional-settlement")
        .await
        .expect("db");
    let room = call("alice@example.test::direct-session");
    let admin = Arc::new(DrainAdmin::new(room.clone(), false));
    let (descriptor, service) =
        provider_with_admin("wss://provider.example.test/", Arc::clone(&admin));
    let owner = authority(
        db.clone(),
        Arc::new(SfuRouter::new(
            Some((*service).clone()),
            Arc::new(NoDedicated),
        )),
    );
    owner
        .select_current(Some((&descriptor, service)), 10, 50)
        .await
        .expect("select");
    let admission = alice_direct_admission();
    let binding = owner
        .bind_authorized_with_actor(
            &room,
            11,
            fixture_admission(&room, std::slice::from_ref(&admission.identity)),
            &AuditActor::Participant(admission.subject.clone()),
            None,
        )
        .await
        .expect("start");
    owner
        .publish_for_participants_with_subjects(
            &room,
            binding.id,
            12,
            fixture_admission(&room, std::slice::from_ref(&admission.identity)),
            std::slice::from_ref(&admission),
            || Some(()),
        )
        .await
        .expect("publish")
        .expect("publication");
    let room_sid = RoomSid::try_new("room-sid").expect("room SID");
    let participant_sid = ParticipantSid::try_new("participant-sid").expect("participant SID");
    let evidence = ObservedCallSids {
        binding_id: Some(binding.id),
        room_sid: Some(room_sid),
        participant_sid: Some(participant_sid.clone()),
        media_generation: None,
        observed_event_at: None,
    };
    assert_eq!(
        owner
            .observe_join_without_credential(&room, binding.id, &admission.identity, &evidence, 13,)
            .await
            .expect("join"),
        ParticipantObservation::Applied
    );
    admin.attribute_to(binding.id);
    let intent = CallTeardownIntentLite {
        call_id: room.clone(),
        binding_id: Some(binding.id),
        target: TeardownTargetLite::RemovedParticipant {
            identity: admission.identity.clone(),
            participant_sid: None,
            cause: ParticipantRemovalCause::Moderation,
        },
        generation: None,
        room_sid: None,
        occupant_session: None,
        unbound_occupant: UnboundOccupantPolicy::Keep,
        session: None,
    };
    let intent_id = persist_intent(&db, &intent).await;

    admin.set_participant_sid(participant_sid);
    // Force bookkeeping failure after the guarded provider operation is
    // confirmed. Provider custody must still be released; the failed audit
    // transaction must not leave a false committed removal.
    db.guard().await.expect("guard").execute(
        "CREATE TRIGGER fail_optional_removal_audit BEFORE INSERT ON audit_records WHEN NEW.event_type='participant_left' BEGIN SELECT RAISE(ABORT, 'fixture audit writer unavailable'); END",
        (),
    ).await.expect("fixture audit failure");
    let before = admin.provider_reads();
    assert_eq!(
        owner
            .execute_removal_for_intent(&intent, &intent_id)
            .await
            .expect("enforcement independent of audit settlement"),
        TeardownExecution::Executed
    );
    assert_eq!(admin.remove_attempts(), 1);
    assert_eq!(admin.provider_reads(), (before.0, before.1 + 1));
    assert_eq!(provider_retry_after(&db, binding.id).await, 0);
    let store = AuditTrailStore::new(db.clone());
    assert_eq!(store.read_call_lifecycle(10).await.expect("audit").len(), 2);
    db.guard()
        .await
        .expect("guard")
        .execute("DROP TRIGGER fail_optional_removal_audit", ())
        .await
        .expect("restore audit writer");
    assert_eq!(
        owner
            .observe_participant_left(
                &room,
                binding.id,
                &admission.identity,
                &evidence,
                chrono::Utc::now().timestamp_millis(),
                ParticipantLeaveReason::Left,
            )
            .await
            .expect("later exact departure"),
        ParticipantObservation::Applied
    );
    let records = store.read_call_lifecycle(10).await.expect("audit");
    assert_eq!(records.len(), 3);
    assert!(records.iter().any(|record| matches!(
        record.event(),
        CallAuditEvent::ParticipantLeft {
            reason: ParticipantLeaveReason::Left,
            ..
        }
    )));
}

#[tokio::test]
async fn confirmed_displacement_records_removed_and_a_replayed_departure_cannot_duplicate_it() {
    let db = Database::in_memory("binding-audit-displacement")
        .await
        .expect("db");
    let room = call("alice@example.test::direct-session");
    let admin = Arc::new(DrainAdmin::new(room.clone(), false));
    let (descriptor, service) =
        provider_with_admin("wss://provider.example.test/", Arc::clone(&admin));
    let authority = authority(
        db.clone(),
        Arc::new(SfuRouter::new(
            Some((*service).clone()),
            Arc::new(NoDedicated),
        )),
    );
    authority
        .select_current(Some((&descriptor, service)), 10, 50)
        .await
        .expect("select");
    let admission = alice_direct_admission();
    let starter = AuditActor::Participant(admission.subject.clone());
    let binding = authority
        .bind_authorized_with_actor(
            &room,
            11,
            fixture_admission(&room, std::slice::from_ref(&admission.identity)),
            &starter,
            None,
        )
        .await
        .expect("bind");
    authority
        .publish_for_participants_with_subjects(
            &room,
            binding.id,
            12,
            fixture_admission(&room, std::slice::from_ref(&admission.identity)),
            std::slice::from_ref(&admission),
            || Some(()),
        )
        .await
        .expect("publish")
        .expect("publication");
    let room_sid = RoomSid::try_new("room-sid").expect("room SID");
    let participant_sid = ParticipantSid::try_new("participant-sid").expect("participant SID");
    admin.attribute_to(binding.id);
    admin.set_participant_sid(participant_sid.clone());
    let evidence = ObservedCallSids {
        binding_id: Some(binding.id),
        room_sid: Some(room_sid.clone()),
        participant_sid: Some(participant_sid.clone()),
        media_generation: None,
        observed_event_at: None,
    };
    assert_eq!(
        authority
            .observe_join_without_credential(&room, binding.id, &admission.identity, &evidence, 13)
            .await
            .expect("provider joined"),
        ParticipantObservation::Applied
    );
    let intent = CallTeardownIntentLite {
        call_id: room.clone(),
        binding_id: Some(binding.id),
        target: TeardownTargetLite::DisplacedParticipant {
            identity: admission.identity.clone(),
            participant_sid: Some(participant_sid),
        },
        generation: None,
        room_sid: Some(room_sid),
        occupant_session: None,
        unbound_occupant: UnboundOccupantPolicy::Keep,
        session: None,
    };
    let intent_id = persist_intent(&db, &intent).await;
    assert_eq!(
        authority
            .execute_removal_for_intent(&intent, &intent_id)
            .await
            .expect("remove"),
        TeardownExecution::Executed
    );
    assert_eq!(
        authority
            .observe_participant_left(
                &room,
                binding.id,
                &admission.identity,
                &evidence,
                14,
                ParticipantLeaveReason::Left,
            )
            .await
            .expect("replay"),
        ParticipantObservation::Duplicate
    );
    // The fake provider still exposes the old exact SID after its first
    // acknowledged remove. A legitimate retry must clean it without
    // reviving the tombstone or appending another departure.
    assert_eq!(
        authority
            .execute_removal_for_intent(&intent, &intent_id)
            .await
            .expect("cleanup previously recorded departure"),
        TeardownExecution::Executed
    );
    assert_eq!(admin.remove_attempts(), 2);
    let records = AuditTrailStore::new(db)
        .read_call_lifecycle(10)
        .await
        .expect("audit");
    assert_eq!(records.len(), 3);
    assert_eq!(
        records[0].event(),
        &CallAuditEvent::ParticipantLeft {
            actor: AuditActor::Service(AuditService::SignalingCleanup),
            sfu: SfuId::from_uuid(binding.provider_id.as_uuid()),
            subject: admission.subject,
            reason: ParticipantLeaveReason::RemovedDisplacedDevice,
            result: AuditResult::Succeeded,
        }
    );
}

#[tokio::test]
async fn terminal_queue_job_retains_uncertain_exact_removal_until_bounded_settlement() {
    let db = Database::in_memory("binding-audit-terminal-settlement")
        .await
        .expect("db");
    let outbox = CallTeardownOutboxStore::try_new(db.clone())
        .await
        .expect("outbox");
    let room = call("alice@example.test::direct-session");
    let admin = Arc::new(DrainAdmin::new(room.clone(), false));
    let (descriptor, service) =
        provider_with_admin("wss://provider.example.test/", Arc::clone(&admin));
    let owner = authority(
        db.clone(),
        Arc::new(SfuRouter::new(
            Some((*service).clone()),
            Arc::new(NoDedicated),
        )),
    );
    owner
        .select_current(Some((&descriptor, service)), 10, 50)
        .await
        .expect("select");
    let admission = alice_direct_admission();
    let binding = owner
        .bind_authorized_with_actor(
            &room,
            11,
            fixture_admission(&room, std::slice::from_ref(&admission.identity)),
            &AuditActor::Participant(admission.subject.clone()),
            None,
        )
        .await
        .expect("bind");
    owner
        .publish_for_participants_with_subjects(
            &room,
            binding.id,
            12,
            fixture_admission(&room, std::slice::from_ref(&admission.identity)),
            std::slice::from_ref(&admission),
            || Some(()),
        )
        .await
        .expect("publish")
        .expect("publication");
    let room_sid = RoomSid::try_new("room-sid").expect("room SID");
    let participant_sid = ParticipantSid::try_new("participant-sid").expect("participant SID");
    admin.attribute_to(binding.id);
    admin.set_participant_sid(participant_sid.clone());
    let evidence = ObservedCallSids {
        binding_id: Some(binding.id),
        room_sid: Some(room_sid),
        participant_sid: Some(participant_sid),
        media_generation: None,
        observed_event_at: None,
    };
    assert_eq!(
        owner
            .observe_join_without_credential(&room, binding.id, &admission.identity, &evidence, 13,)
            .await
            .expect("join"),
        ParticipantObservation::Applied
    );
    let intent = CallTeardownIntentLite {
        call_id: room.clone(),
        binding_id: Some(binding.id),
        target: TeardownTargetLite::RemovedParticipant {
            identity: admission.identity.clone(),
            participant_sid: None,
            cause: ParticipantRemovalCause::Moderation,
        },
        generation: None,
        room_sid: None,
        occupant_session: None,
        unbound_occupant: UnboundOccupantPolicy::Keep,
        session: None,
    };
    let intent_id = outbox
        .enqueue(intent.clone().into())
        .await
        .expect("queue removal");
    let job = outbox
        .claim_due(1)
        .await
        .expect("claim")
        .pop()
        .expect("job");
    assert_eq!(job.intent_id, intent_id);
    let gate = admin.pause_next_failed_remove();
    let (result, ()) = tokio::join!(
        owner.execute_removal_for_intent(&intent, &intent_id),
        async {
            tokio::time::timeout(Duration::from_secs(2), gate.entered.notified())
                .await
                .expect("provider started");
            gate.release.notify_one();
        }
    );
    assert!(matches!(
        result,
        Err(CallBindingAuthorityError::Provider(
            SfuError::AdminCallFailed { .. }
        ))
    ));
    assert_eq!(admin.remove_attempts(), 1);
    let retry_after = provider_retry_after(&db, binding.id).await;
    assert!(retry_after > chrono::Utc::now().timestamp_millis());

    // Claim loss cannot change the row status or settle someone else's
    // uncertain provider operation.
    let mut unclaimed = job.clone();
    unclaimed.claim_token = None;
    assert!(!outbox
        .fail_claim(&unclaimed, CallTeardownLastError::ProducerNeverDrained)
        .await
        .expect("lost claim ignored"));
    assert_eq!(provider_retry_after(&db, binding.id).await, retry_after);
    assert!(outbox
        .fail_claim(&job, CallTeardownLastError::ProducerNeverDrained)
        .await
        .expect("terminal queue outcome"));
    assert_eq!(
        outbox
            .find(&intent_id)
            .await
            .expect("status")
            .expect("terminal row")
            .status,
        CallTeardownStatus::Failed
    );
    assert_eq!(
        outbox
            .prune_failed()
            .await
            .expect("live quarantine not pruned"),
        0
    );
    assert_eq!(provider_retry_after(&db, binding.id).await, retry_after);
    assert!(matches!(
        owner
            .admit_exact_for_participants(
                &room,
                binding.id,
                14,
                fixture_admission(&room, std::slice::from_ref(&admission.identity)),
            )
            .await,
        Err(CallBindingAuthorityError::Store(
            CallBindingError::TerminationInProgress
        ))
    ));

    // Advance only the fixture's provider settlement clock. The failed row
    // stays terminal and need not be executed again to release its fence.
    db.guard()
        .await
        .expect("guard")
        .execute(
            "UPDATE call_sfu_bindings SET provider_retry_after_ms=0 WHERE binding_id=?",
            waddle_server::db_params![binding.id.to_string()],
        )
        .await
        .expect("settlement elapsed");
    assert_eq!(outbox.prune_failed().await.expect("bounded settlement"), 0);
    assert_eq!(provider_retry_after(&db, binding.id).await, 0);
    assert!(owner
        .admit_exact_for_participants(
            &room,
            binding.id,
            15,
            fixture_admission(&room, std::slice::from_ref(&admission.identity)),
        )
        .await
        .expect("admission restored")
        .is_some());
    assert!(matches!(
        owner.execute_removal_for_intent(&intent, &intent_id).await,
        Err(CallBindingAuthorityError::ProviderOperationBusy)
    ));
    assert_eq!(
        admin.remove_attempts(),
        1,
        "terminal job cannot acquire fresh provider custody"
    );
    assert_eq!(
        owner
            .observe_participant_left(
                &room,
                binding.id,
                &admission.identity,
                &evidence,
                chrono::Utc::now().timestamp_millis(),
                ParticipantLeaveReason::Left,
            )
            .await
            .expect("later voluntary departure"),
        ParticipantObservation::Applied
    );
    let records = AuditTrailStore::new(db)
        .read_call_lifecycle(10)
        .await
        .expect("audit");
    assert!(records.iter().any(|record| matches!(
        record.event(),
        CallAuditEvent::ParticipantLeft {
            reason: ParticipantLeaveReason::Left,
            ..
        }
    )));
    assert!(!records.iter().any(|record| matches!(
        record.event(),
        CallAuditEvent::ParticipantLeft {
            reason: ParticipantLeaveReason::RemovedByModeration,
            ..
        }
    )));
}

#[tokio::test]
async fn a_bound_call_keeps_its_provider_until_a_confirmed_end() {
    let db = Database::in_memory("binding-router").await.expect("db");
    let (old_descriptor, old) = provider("wss://old.example.test/");
    let (new_descriptor, new) = provider("wss://new.example.test/");
    let router = Arc::new(SfuRouter::new(Some((*new).clone()), Arc::new(NoDedicated)));
    let authority = authority(db.clone(), Arc::clone(&router));
    authority
        .select_current(Some((&old_descriptor, Arc::clone(&old))), 10, 50)
        .await
        .expect("select old");
    let room = call("room@muc.example.test");
    let original = authority
        .bind_authorized(&room, 11)
        .await
        .expect("bind call");
    authority
        .select_current(Some((&new_descriptor, Arc::clone(&new))), 20, 50)
        .await
        .expect("replace provider");
    let refreshed = authority.bind_authorized(&room, 21).await.expect("rejoin");
    assert_eq!(refreshed.id, original.id);
    assert_eq!(refreshed.provider_id, original.provider_id);
    let original = refreshed;
    let identity = Identity::from_jid("alice@example.test/device".parse().expect("jid"));
    let token = router
        .issue_join_token(
            &waddle_sfu::MintGrant::unchecked(&room, &identity),
            MediaCapabilities::direct_call_peer(),
        )
        .expect("join");
    assert_eq!(token.url.as_str(), "wss://old.example.test/");
    let fresh = call("fresh@muc.example.test");
    authority
        .bind_authorized(&fresh, 22)
        .await
        .expect("new call");
    assert_eq!(
        router
            .issue_join_token(
                &waddle_sfu::MintGrant::unchecked(&fresh, &identity),
                MediaCapabilities::direct_call_peer()
            )
            .expect("new token")
            .url
            .as_str(),
        "wss://new.example.test/"
    );
    assert!(authority
        .bind_authorized(&call("room@muc.foreign.test"), 23)
        .await
        .is_err());
    assert_eq!(
        authority.due_bindings(50).await.expect("due"),
        vec![original.clone()]
    );
    assert!(authority
        .end_confirmed(&original, 51, BindingEndReason::SfuDrained)
        .await
        .expect("end"));
    finish_terminal_cleanup(&db, original.id).await;
    let next = authority
        .bind_authorized(&room, 52)
        .await
        .expect("reuse room");
    assert_ne!(original.id, next.id);
    assert!(!authority
        .end_confirmed(&original, 53, BindingEndReason::Completed)
        .await
        .expect("stale end"));
    assert_eq!(router.binding_id(&room), Some(next.id));
}

#[tokio::test]
async fn rehydration_never_routes_an_unavailable_old_provider_to_the_new_one() {
    let db = Database::in_memory("binding-recovery").await.expect("db");
    let (old_descriptor, old) = provider("wss://old.example.test/");
    let (new_descriptor, new) = provider("wss://new.example.test/");
    let room = call("room@muc.example.test");
    let original_authority = authority(
        db.clone(),
        Arc::new(SfuRouter::new(Some((*old).clone()), Arc::new(NoDedicated))),
    );
    original_authority
        .select_current(Some((&old_descriptor, Arc::clone(&old))), 10, 50)
        .await
        .expect("select old");
    let binding = original_authority
        .bind_authorized(&room, 11)
        .await
        .expect("bind");
    original_authority
        .select_current(Some((&new_descriptor, Arc::clone(&new))), 20, 50)
        .await
        .expect("replace");
    drop(original_authority);

    let recovered_router = Arc::new(SfuRouter::new(Some((*new).clone()), Arc::new(NoDedicated)));
    let recovered = authority(db, Arc::clone(&recovered_router));
    recovered
        .recover(|record| {
            (record.descriptor.endpoint() == new.endpoint()).then(|| Arc::clone(&new))
        })
        .await
        .expect("recover");
    assert_eq!(recovered_router.binding_id(&room), Some(binding.id));
    let identity = Identity::from_jid("alice@example.test/device".parse().expect("jid"));
    assert!(recovered_router
        .issue_join_token(
            &waddle_sfu::MintGrant::unchecked(&room, &identity),
            MediaCapabilities::direct_call_peer()
        )
        .is_err());
    assert!(recovered.bind_authorized(&room, 21).await.is_err());
    recovered
        .recover(|record| {
            if record.descriptor.endpoint() == old.endpoint() {
                Some(Arc::clone(&old))
            } else if record.descriptor.endpoint() == new.endpoint() {
                Some(Arc::clone(&new))
            } else {
                None
            }
        })
        .await
        .expect("recover retained credentials");
    assert_eq!(
        recovered
            .bind_authorized(&room, 22)
            .await
            .expect("original")
            .id,
        binding.id
    );
    assert_eq!(
        recovered_router
            .issue_join_token(
                &waddle_sfu::MintGrant::unchecked(&room, &identity),
                MediaCapabilities::direct_call_peer()
            )
            .expect("join old")
            .url
            .as_str(),
        "wss://old.example.test/"
    );
}

#[tokio::test]
async fn stale_projection_reconciles_only_when_its_exact_incarnation_has_ended() {
    let db = Database::in_memory("binding-replicas").await.expect("db");
    let (old_descriptor, old_a) = provider("wss://old.example.test/");
    let (new_descriptor, new_a) = provider("wss://new.example.test/");
    let (_, old_b) = provider("wss://old.example.test/");
    let (_, new_b) = provider("wss://new.example.test/");
    let router_a = Arc::new(SfuRouter::new(
        Some((*new_a).clone()),
        Arc::new(NoDedicated),
    ));
    let router_b = Arc::new(SfuRouter::new(
        Some((*new_b).clone()),
        Arc::new(NoDedicated),
    ));
    let authority_a = authority(db.clone(), Arc::clone(&router_a));
    let authority_b = authority(db.clone(), Arc::clone(&router_b));
    let room = call("room@muc.example.test");
    authority_a
        .select_current(Some((&old_descriptor, Arc::clone(&old_a))), 10, 50)
        .await
        .expect("select old");
    let first = authority_a
        .bind_authorized(&room, 11)
        .await
        .expect("initial binding");
    authority_a
        .select_current(Some((&new_descriptor, Arc::clone(&new_a))), 12, 50)
        .await
        .expect("replace");
    authority_b
        .recover(|record| {
            if record.descriptor.endpoint() == old_b.endpoint() {
                Some(Arc::clone(&old_b))
            } else if record.descriptor.endpoint() == new_b.endpoint() {
                Some(Arc::clone(&new_b))
            } else {
                None
            }
        })
        .await
        .expect("recover on second authority");

    // A different process ends the old room and reuses its name on the
    // replacement provider. This process still has the old projection.
    assert!(authority_b
        .end_confirmed(&first, 20, BindingEndReason::Completed)
        .await
        .expect("remote end"));
    finish_terminal_cleanup(&db, first.id).await;
    let second = authority_b
        .bind_authorized(&room, 21)
        .await
        .expect("remote reuse");
    assert_eq!(router_a.binding_id(&room), Some(first.id));
    assert_ne!(first.id, second.id);
    assert_eq!(
        authority_a
            .bind_authorized(&room, 22)
            .await
            .expect("incumbent on replica A")
            .id,
        second.id
    );
    assert_eq!(router_a.binding_id(&room), Some(second.id));
    let identity = Identity::from_jid("alice@example.test/device".parse().expect("jid"));
    assert_eq!(
        router_a
            .issue_join_token(
                &waddle_sfu::MintGrant::unchecked(&room, &identity),
                MediaCapabilities::direct_call_peer()
            )
            .expect("join")
            .url
            .as_str(),
        "wss://new.example.test/"
    );
    assert!(!authority_a
        .end_confirmed(&first, 23, BindingEndReason::Completed)
        .await
        .expect("stale end"));
    assert_eq!(router_a.binding_id(&room), Some(second.id));

    // A delayed end for this exact cached incarnation releases it even
    // when another process has already won the durable terminal CAS.
    assert!(authority_b
        .end_confirmed(&second, 24, BindingEndReason::Completed)
        .await
        .expect("remote end"));
    assert!(!authority_a
        .end_confirmed(&second, 25, BindingEndReason::Completed)
        .await
        .expect("duplicate end"));
    assert_eq!(router_a.binding_id(&room), None);
    finish_terminal_cleanup(&db, second.id).await;

    // Resolve also replaces a stale incumbent and clears it when the
    // durable store proves that exact incarnation is terminal.
    let third = authority_b
        .bind_authorized(&room, 26)
        .await
        .expect("third call");
    assert_eq!(
        authority_a.resolve_existing(&room).await.expect("resolve"),
        Some(third.clone())
    );
    assert!(authority_b
        .end_confirmed(&third, 27, BindingEndReason::Completed)
        .await
        .expect("remote end"));
    finish_terminal_cleanup(&db, third.id).await;
    let fourth = authority_b
        .bind_authorized(&room, 28)
        .await
        .expect("fourth call");
    assert_eq!(router_a.binding_id(&room), Some(third.id));
    assert_eq!(
        authority_a
            .resolve_existing(&room)
            .await
            .expect("resolve replacement"),
        Some(fourth.clone())
    );
    assert_eq!(router_a.binding_id(&room), Some(fourth.id));
    assert!(authority_b
        .end_confirmed(&fourth, 29, BindingEndReason::Completed)
        .await
        .expect("remote end"));
    assert_eq!(
        authority_a
            .resolve_existing(&room)
            .await
            .expect("resolve ended"),
        None
    );
    assert_eq!(router_a.binding_id(&room), None);
    finish_terminal_cleanup(&db, fourth.id).await;

    // Recovery on an already-live replica must reconcile the same stale
    // route, both when a new incumbent exists and when none exists.
    let fifth = authority_b
        .bind_authorized(&room, 30)
        .await
        .expect("fifth call");
    authority_a.recover(|_| None).await.expect("project fifth");
    assert_eq!(router_a.binding_id(&room), Some(fifth.id));
    assert!(authority_b
        .end_confirmed(&fifth, 31, BindingEndReason::Completed)
        .await
        .expect("remote end"));
    finish_terminal_cleanup(&db, fifth.id).await;
    let sixth = authority_b
        .bind_authorized(&room, 32)
        .await
        .expect("sixth call");
    authority_a
        .recover(|_| None)
        .await
        .expect("replace stale during recovery");
    assert_eq!(router_a.binding_id(&room), Some(sixth.id));
    assert!(authority_b
        .end_confirmed(&sixth, 33, BindingEndReason::Completed)
        .await
        .expect("remote end"));
    authority_a
        .recover(|_| None)
        .await
        .expect("clear stale during recovery");
    assert_eq!(router_a.binding_id(&room), None);
}

#[tokio::test]
async fn absent_durable_evidence_does_not_release_a_projected_call() {
    let db = Database::in_memory("binding-no-terminal-proof")
        .await
        .expect("db");
    let (_, provider) = provider("wss://provider.example.test/");
    let router = Arc::new(SfuRouter::new(
        Some((*provider).clone()),
        Arc::new(NoDedicated),
    ));
    let authority = authority(db, Arc::clone(&router));
    let room = call("room@muc.example.test");
    let unknown = waddle_sfu::CallBindingId::from_uuid(uuid::Uuid::new_v4());
    router
        .install_unavailable_binding(room.clone(), unknown)
        .expect("install reservation");
    assert!(authority.resolve_existing(&room).await.is_err());
    assert_eq!(router.binding_id(&room), Some(unknown));
}

#[tokio::test]
async fn disabling_a_provider_retains_only_incumbents_until_the_drain_cutoff() {
    let db = Database::in_memory("binding-disabled").await.expect("db");
    let (descriptor, old) = provider("wss://old.example.test/");
    let (_, fallback) = provider("wss://fallback.example.test/");
    let router = Arc::new(SfuRouter::new(
        Some((*fallback).clone()),
        Arc::new(NoDedicated),
    ));
    let authority = authority(db, Arc::clone(&router));
    authority
        .select_current(Some((&descriptor, Arc::clone(&old))), 10, 50)
        .await
        .expect("select");
    let room = call("room@muc.example.test");
    let incumbent = authority.bind_authorized(&room, 11).await.expect("bind");
    assert!(authority
        .select_current(None, 20, 50)
        .await
        .expect("disable")
        .is_none());
    let fresh = call("fresh@muc.example.test");
    assert_eq!(
        authority
            .admit_existing(&fresh, 21)
            .await
            .expect("no incumbent"),
        None
    );
    assert!(matches!(
        authority.bind_authorized(&fresh, 21).await,
        Err(CallBindingAuthorityError::Store(
            CallBindingError::NoAcceptingProvider
        ))
    ));
    assert!(router.binding_id(&fresh).is_none());
    let refreshed = authority
        .bind_authorized(&room, 49)
        .await
        .expect("incumbent");
    assert_eq!(refreshed.id, incumbent.id);
    let incumbent = refreshed;
    let identity = Identity::from_jid("alice@example.test/device".parse().expect("jid"));
    assert_eq!(
        router
            .issue_join_token(
                &waddle_sfu::MintGrant::unchecked(&room, &identity),
                MediaCapabilities::direct_call_peer()
            )
            .expect("join")
            .url
            .as_str(),
        "wss://old.example.test/"
    );
    assert!(matches!(
        authority.bind_authorized(&room, 50).await,
        Err(CallBindingAuthorityError::Store(
            CallBindingError::DrainDeadlineReached
        ))
    ));
    assert_eq!(
        authority.due_bindings(50).await.expect("due"),
        vec![incumbent.clone()]
    );
    assert_eq!(router.binding_id(&room), Some(incumbent.id));
    assert!(authority
        .end_confirmed(&incumbent, 51, BindingEndReason::SfuDrained)
        .await
        .expect("end"));
    assert!(authority
        .due_bindings(51)
        .await
        .expect("due after end")
        .is_empty());
    assert!(router.binding_id(&room).is_none());
}

#[tokio::test]
async fn forced_drain_retries_the_exact_provider_and_keeps_room_reserved_until_confirmation() {
    let db = Database::in_memory("binding-forced-drain")
        .await
        .expect("db");
    let room = call("room@muc.example.test");
    let old_admin = Arc::new(DrainAdmin::new(room.clone(), true));
    let new_admin = Arc::new(DrainAdmin::new(room.clone(), false));
    let (old_descriptor, old) =
        provider_with_admin("wss://old.example.test/", Arc::clone(&old_admin));
    let (new_descriptor, new) =
        provider_with_admin("wss://new.example.test/", Arc::clone(&new_admin));
    let router = Arc::new(SfuRouter::new(Some((*new).clone()), Arc::new(NoDedicated)));
    let authority = authority(db.clone(), Arc::clone(&router));
    authority
        .select_current(Some((&old_descriptor, Arc::clone(&old))), 10, 50)
        .await
        .expect("select old");
    let binding = authority.bind_authorized(&room, 11).await.expect("bind");
    let room_sid = RoomSid::try_new("room-sid").expect("SID");
    assert!(authority
        .observe_room(&room, binding.id, &room_sid)
        .await
        .expect("authenticated room"));
    authority
        .select_current(Some((&new_descriptor, Arc::clone(&new))), 20, 50)
        .await
        .expect("replace");
    let not_due = authority.drain_due(49).await.expect("before deadline");
    assert_eq!(not_due.attempted, 0);
    let failed = authority
        .drain_due(50)
        .await
        .expect("retryable provider outage");
    assert_eq!(failed.attempted, 1);
    assert_eq!(failed.ended, 0);
    assert_eq!(failed.pending, 1);
    assert_eq!(old_admin.attempts(), 1);
    assert_eq!(new_admin.attempts(), 0, "must not touch the replacement");
    let pending = authority
        .binding(&room, binding.id)
        .await
        .expect("lookup")
        .expect("still bound");
    assert_eq!(pending.termination_requested_at_ms, Some(50));
    assert!(pending.end.is_none());
    assert_eq!(router.binding_id(&room), Some(binding.id));
    assert!(matches!(
        authority.admit_existing(&room, 51).await,
        Err(CallBindingAuthorityError::Store(
            CallBindingError::TerminationInProgress
        ))
    ));
    assert!(!authority
        .end_confirmed(&binding, 51, BindingEndReason::Completed)
        .await
        .expect("racing room_finished"));
    assert_eq!(router.binding_id(&room), Some(binding.id));

    authority
        .select_current(Some((&old_descriptor, Arc::clone(&old))), 51, 80)
        .await
        .expect("reactivate old while pending");
    assert!(matches!(
        authority.bind_authorized(&room, 52).await,
        Err(CallBindingAuthorityError::Store(
            CallBindingError::TerminationInProgress
        ))
    ));
    // The failed HTTP request's outcome is uncertain. A retry may not
    // immediately seize the binding reservation or issue another delete.
    assert_eq!(authority.drain_due(52).await.expect("backoff").attempted, 0);
    assert_eq!(old_admin.attempts(), 1);
    // Even after a successful media delete, a failure to append the
    // terminal MUC cleanup must roll back the durable end and retain the
    // name fence. The retry can confirm absence without deleting twice.
    let conn = db.guard().await.expect("db guard");
    conn.execute_batch("CREATE TRIGGER fail_terminal_cleanup BEFORE INSERT ON call_teardown_outbox BEGIN SELECT RAISE(ABORT, 'test cleanup failure'); END;")
        .await.expect("fail append");
    let first_retry = provider_retry_after(&db, binding.id).await;
    assert!(first_retry >= 120_050);
    assert!(matches!(
        authority.drain_due(first_retry).await,
        Err(CallBindingAuthorityError::Outbox(_))
    ));
    assert!(authority
        .binding(&room, binding.id)
        .await
        .expect("binding")
        .expect("record")
        .end
        .is_none());
    assert_eq!(router.binding_id(&room), Some(binding.id));
    conn.execute("DROP TRIGGER fail_terminal_cleanup", ())
        .await
        .expect("restore append");
    let second_retry = provider_retry_after(&db, binding.id).await;
    assert!(second_retry >= first_retry + 240_000);
    let succeeded = authority.drain_due(second_retry).await.expect("retry");
    assert_eq!(succeeded.attempted, 1);
    assert_eq!(succeeded.ended, 1);
    assert_eq!(succeeded.pending, 0);
    assert_eq!(old_admin.attempts(), 2);
    assert_eq!(new_admin.attempts(), 0);
    let ended = authority
        .binding(&room, binding.id)
        .await
        .expect("lookup")
        .expect("record");
    assert_eq!(
        ended.end.expect("terminal").reason,
        BindingEndReason::SfuDrained
    );
    assert_eq!(succeeded.ended_bindings, vec![ended]);
    let mut cleanup = conn
        .query(
            "SELECT action FROM call_teardown_outbox WHERE binding_id=?",
            waddle_server::db_params![binding.id.to_string()],
        )
        .await
        .expect("terminal cleanup");
    let row = cleanup
        .next()
        .await
        .expect("row")
        .expect("terminal cleanup queued");
    assert_eq!(row.get::<String>(0).expect("action"), "muji_room_sweep");
    assert!(
        cleanup.next().await.expect("row").is_none(),
        "one exact cleanup"
    );
    assert!(router.binding_id(&room).is_none());
    assert!(matches!(
        authority.bind_authorized(&room, second_retry + 100).await,
        Err(CallBindingAuthorityError::Store(
            CallBindingError::TerminalCleanupPending
        ))
    ));
    finish_terminal_cleanup(&db, binding.id).await;
    let next = authority
        .bind_authorized(&room, second_retry + 100)
        .await
        .expect("new incarnation after confirmation");
    assert_ne!(next.id, binding.id);
    assert_eq!(
        authority
            .drain_due(second_retry + 101)
            .await
            .expect("no stale retry")
            .attempted,
        0
    );
    assert_eq!(router.binding_id(&room), Some(next.id));
}

#[tokio::test]
async fn room_finished_needs_the_exact_observed_sid_after_name_reuse() {
    let db = Database::in_memory("binding-room-incarnation")
        .await
        .expect("db");
    let (descriptor, provider) = provider("wss://old.example.test/");
    let router = Arc::new(SfuRouter::new(
        Some((*provider).clone()),
        Arc::new(NoDedicated),
    ));
    let current = authority(db.clone(), Arc::clone(&router));
    current
        .select_current(Some((&descriptor, Arc::clone(&provider))), 10, 50)
        .await
        .expect("select");
    let room = call("room@muc.example.test");
    let old_sid = RoomSid::try_new("old-room-sid").expect("SID");
    let next_sid = RoomSid::try_new("new-room-sid").expect("SID");
    let first = current.bind_authorized(&room, 11).await.expect("bind");
    assert!(!current
        .end_observed_room(&room, first.id, &old_sid, first.last_admitted_at_ms, 12)
        .await
        .expect("unobserved finish"));
    assert!(current
        .observe_room(&room, first.id, &old_sid)
        .await
        .expect("authenticated observation"));
    assert!(current
        .observe_room(&room, first.id, &old_sid)
        .await
        .expect("idempotent observation"));
    assert!(!current
        .observe_room(&room, first.id, &next_sid)
        .await
        .expect("conflicting SID"));
    assert!(!current
        .end_observed_room(&room, first.id, &next_sid, first.last_admitted_at_ms, 13)
        .await
        .expect("wrong SID"));
    // A rejoin at the same wall-clock instant must still advance the
    // admission revision and invalidate a racing provider absence probe.
    let refreshed = current
        .admit_existing(&room, 11)
        .await
        .expect("rejoin")
        .expect("incumbent");
    assert_eq!(refreshed.id, first.id);
    assert_eq!(refreshed.last_admitted_at_ms, first.last_admitted_at_ms + 1);
    assert!(!current
        .end_observed_room(&room, first.id, &old_sid, first.last_admitted_at_ms, 13)
        .await
        .expect("stale absence probe"));
    assert!(current
        .end_observed_room(&room, first.id, &old_sid, refreshed.last_admitted_at_ms, 14)
        .await
        .expect("end exact room"));
    finish_terminal_cleanup(&db, first.id).await;
    let next = current.bind_authorized(&room, 15).await.expect("new call");
    assert_ne!(first.id, next.id);
    assert!(!current
        .end_observed_room(&room, first.id, &old_sid, refreshed.last_admitted_at_ms, 16)
        .await
        .expect("old finish"));
    assert!(!current
        .observe_room(&room, first.id, &old_sid)
        .await
        .expect("old observation"));
    assert!(!current
        .end_observed_room(&room, next.id, &old_sid, next.last_admitted_at_ms, 16)
        .await
        .expect("new call has no evidence"));
    assert_eq!(router.binding_id(&room), Some(next.id));
    assert!(current
        .observe_room(&room, next.id, &next_sid)
        .await
        .expect("new room evidence"));

    // A restart needs no process-local media registry to validate the
    // persisted room SID; a late old finish still cannot end it.
    let recovered_router = Arc::new(SfuRouter::new(
        Some((*provider).clone()),
        Arc::new(NoDedicated),
    ));
    let recovered = authority(db, Arc::clone(&recovered_router));
    recovered
        .recover(|_| Some(Arc::clone(&provider)))
        .await
        .expect("recover");
    assert!(!recovered
        .end_observed_room(&room, next.id, &old_sid, next.last_admitted_at_ms, 17)
        .await
        .expect("late old finish"));
    assert!(recovered
        .end_observed_room(&room, next.id, &next_sid, next.last_admitted_at_ms, 18)
        .await
        .expect("end observed room"));
}

#[tokio::test]
async fn abandoned_admission_reaper_waits_for_token_expiry_and_exact_provider_absence() {
    let db = Database::in_memory("binding-unused").await.expect("db");
    let room = call("unused@muc.example.test");
    let other_room = call("unobserved-live@muc.example.test");
    // The provider inventory has the second room, but never created the
    // first. No participant webhook was observed for either binding.
    let admin = Arc::new(DrainAdmin::new(other_room.clone(), false));
    let (descriptor, handle) =
        provider_with_admin("wss://provider.example.test/", Arc::clone(&admin));
    let router = Arc::new(SfuRouter::new(
        Some((*handle).clone()),
        Arc::new(NoDedicated),
    ));
    let authority = authority(db, Arc::clone(&router));
    authority
        .select_current(Some((&descriptor, Arc::clone(&handle))), 10, 50)
        .await
        .expect("select");
    let first = authority.bind_authorized(&room, 11).await.expect("reserve");
    let second = authority
        .bind_authorized(&other_room, 11)
        .await
        .expect("reserve live");
    let lifetime = (waddle_sfu::MAX_TOKEN_TTL_SECONDS + waddle_sfu::RECONCILE_GRACE_SECONDS) * 1000;
    let refreshed = authority
        .admit_existing(&room, 12)
        .await
        .expect("refresh")
        .expect("binding");
    assert_eq!(refreshed.id, first.id);
    assert_eq!(
        authority
            .reconcile_media_bindings(11 + lifetime)
            .await
            .expect("still within latest token window")
            .reaped,
        0
    );
    assert_eq!(router.binding_id(&room), Some(first.id));
    assert_eq!(
        authority
            .reconcile_media_bindings(12 + lifetime)
            .await
            .expect("reap only absent")
            .reaped,
        1
    );
    assert_eq!(
        authority
            .binding(&room, first.id)
            .await
            .expect("binding")
            .expect("record")
            .end
            .expect("terminal")
            .reason,
        BindingEndReason::Cancelled
    );
    assert_eq!(router.binding_id(&room), None);
    assert_eq!(router.binding_id(&other_room), Some(second.id));
    assert_eq!(
        admin.attempts(),
        0,
        "absence reaper must not delete a live room"
    );
}

#[tokio::test]
async fn reconciliation_learns_only_exact_media_evidence_and_reaps_a_missing_finish() {
    let db = Database::in_memory("binding-media-reconcile")
        .await
        .expect("db");
    let room = call("room@muc.example.test");
    let admin = Arc::new(DrainAdmin::new(room.clone(), false));
    let (descriptor, handle) =
        provider_with_admin("wss://provider.example.test/", Arc::clone(&admin));
    let router = Arc::new(SfuRouter::new(
        Some((*handle).clone()),
        Arc::new(NoDedicated),
    ));
    let authority = authority(db, Arc::clone(&router));
    authority
        .select_current(Some((&descriptor, handle)), 10, 50)
        .await
        .expect("select");
    let binding = authority.bind_authorized(&room, 11).await.expect("bind");
    admin.attribute_to(CallBindingId::from_uuid(uuid::Uuid::new_v4()));
    assert_eq!(
        authority
            .reconcile_media_bindings(12)
            .await
            .expect("wrong attribute")
            .observed,
        0
    );
    assert!(authority
        .binding(&room, binding.id)
        .await
        .expect("binding")
        .expect("record")
        .observed_room_sid
        .is_none());
    admin.attribute_to(binding.id);
    assert_eq!(
        authority
            .reconcile_media_bindings(13)
            .await
            .expect("exact attribute")
            .observed,
        1
    );
    assert_eq!(
        authority
            .binding(&room, binding.id)
            .await
            .expect("binding")
            .expect("record")
            .observed_room_sid,
        Some(RoomSid::try_new("room-sid").expect("SID"))
    );
    admin.disappear();
    assert_eq!(
        authority
            .reconcile_media_bindings(30_010)
            .await
            .expect("grace")
            .ended,
        0
    );
    assert_eq!(
        authority
            .reconcile_media_bindings(30_011)
            .await
            .expect("natural end")
            .ended,
        1
    );
    assert_eq!(
        authority
            .binding(&room, binding.id)
            .await
            .expect("lookup")
            .expect("record")
            .end
            .expect("terminal")
            .reason,
        BindingEndReason::Completed
    );
    assert!(router.binding_id(&room).is_none());
    assert_eq!(admin.attempts(), 0);
}

#[tokio::test]
async fn publication_refreshes_only_the_exact_incarnation_and_rolls_back_unsent_effects() {
    let db = Database::in_memory("binding-publish").await.expect("db");
    let (descriptor, handle) = provider("wss://provider.example.test/");
    let router = Arc::new(SfuRouter::new(
        Some((*handle).clone()),
        Arc::new(NoDedicated),
    ));
    let authority = authority(db.clone(), Arc::clone(&router));
    authority
        .select_current(Some((&descriptor, handle)), 10, 50)
        .await
        .expect("select");
    let room = call("room@muc.example.test");
    let first = authority.bind_authorized(&room, 11).await.expect("bind");
    assert_eq!(
        authority
            .publish(&room, first.id, 11, || Some("published"))
            .await
            .expect("publish"),
        Some("published")
    );
    let committed = authority
        .binding(&room, first.id)
        .await
        .expect("lookup")
        .expect("record");
    assert_eq!(committed.last_admitted_at_ms, first.last_admitted_at_ms + 1);
    assert_eq!(
        authority
            .publish::<()>(&room, first.id, 13, || None)
            .await
            .expect("suppressed"),
        None
    );
    assert_eq!(
        authority.binding(&room, first.id).await.expect("lookup"),
        Some(committed.clone())
    );
    assert!(authority
        .end_confirmed(&committed, 20, BindingEndReason::Completed)
        .await
        .expect("end"));
    assert_eq!(
        authority
            .admit_exact(&room, first.id, 20)
            .await
            .expect("stale exact admission"),
        None
    );
    assert_eq!(
        authority
            .resolve_existing(&room)
            .await
            .expect("no successor"),
        None
    );
    finish_terminal_cleanup(&db, committed.id).await;
    let next = authority.bind_authorized(&room, 21).await.expect("reuse");
    assert_eq!(
        authority
            .admit_exact(&room, first.id, 22)
            .await
            .expect("stale exact admission with successor"),
        None
    );
    assert_eq!(
        authority
            .binding(&room, next.id)
            .await
            .expect("successor unchanged"),
        Some(next.clone())
    );
    assert_eq!(
        authority
            .publish::<()>(&room, first.id, 22, || panic!("stale closure must not run"))
            .await
            .expect("stale publication"),
        None
    );
    assert_eq!(
        authority.binding(&room, next.id).await.expect("lookup"),
        Some(next.clone())
    );
    authority.detach().await;
    assert!(router.binding_id(&room).is_none());
    assert!(matches!(
        authority
            .publish::<()>(&room, next.id, 23, || panic!(
                "detached closure must not run"
            ))
            .await,
        Err(CallBindingAuthorityError::Detached)
    ));
    let store = waddle_server::call_binding::CallBindingStore::new(db);
    assert_eq!(
        store
            .active_binding(&room)
            .await
            .expect("durable state untouched"),
        Some(next)
    );
}

#[tokio::test]
async fn provider_teardown_is_fenced_by_the_durable_binding_not_the_latest_route() {
    let db = Database::in_memory("binding-teardown-rpc")
        .await
        .expect("db");
    let room = call("room@muc.example.test");
    let old_admin = Arc::new(DrainAdmin::new(room.clone(), false));
    let new_admin = Arc::new(DrainAdmin::new(room.clone(), false));
    old_admin.disappear();
    let (old_descriptor, old) =
        provider_with_admin("wss://old.example.test/", Arc::clone(&old_admin));
    let (new_descriptor, new) =
        provider_with_admin("wss://new.example.test/", Arc::clone(&new_admin));
    let router = Arc::new(SfuRouter::new(Some((*new).clone()), Arc::new(NoDedicated)));
    let authority = authority(db.clone(), Arc::clone(&router));
    authority
        .select_current(Some((&old_descriptor, Arc::clone(&old))), 10, 50)
        .await
        .expect("select old");
    let binding = authority.bind_authorized(&room, 11).await.expect("bind");
    authority
        .select_current(Some((&new_descriptor, Arc::clone(&new))), 20, 50)
        .await
        .expect("replace");
    old.reconciler
        .reconcile_active_calls(chrono::Duration::zero())
        .await;
    let intent = CallTeardownIntentLite {
        call_id: room.clone(),
        binding_id: Some(binding.id),
        target: TeardownTargetLite::Room,
        generation: None,
        room_sid: None,
        occupant_session: None,
        unbound_occupant: UnboundOccupantPolicy::Keep,
        session: None,
    };
    let intent_id = persist_intent(&db, &intent).await;
    assert_eq!(
        authority
            .execute_teardown_for_intent(&intent, &intent_id)
            .await
            .expect("exact old provider"),
        TeardownExecution::Executed
    );
    assert_eq!(old_admin.attempts(), 1);
    assert_eq!(new_admin.attempts(), 0);
    assert!(authority
        .end_confirmed(&binding, 21, BindingEndReason::Completed)
        .await
        .expect("end"));
    finish_terminal_cleanup(&db, binding.id).await;
    let next = authority.bind_authorized(&room, 22).await.expect("reuse");
    assert_ne!(binding.id, next.id);
    assert_eq!(
        authority
            .execute_teardown_for_intent(&intent, &intent_id)
            .await
            .expect("stale binding"),
        TeardownExecution::StaleGeneration
    );
    assert_eq!(old_admin.attempts(), 1);
    assert_eq!(new_admin.attempts(), 0);
    assert_eq!(router.binding_id(&room), Some(next.id));
}

#[tokio::test]
async fn held_forced_delete_does_not_hold_writer_or_allow_competing_completion() {
    let db = Database::in_memory("binding-held-delete")
        .await
        .expect("db");
    let room = call("held@muc.example.test");
    let fresh = call("another@muc.example.test");
    let old_admin = Arc::new(DrainAdmin::new(room.clone(), false));
    let gate = old_admin.pause_next_delete();
    let (old_descriptor, old) =
        provider_with_admin("wss://old.example.test/", Arc::clone(&old_admin));
    let (new_descriptor, new) = provider("wss://new.example.test/");
    let router = Arc::new(SfuRouter::new(Some((*new).clone()), Arc::new(NoDedicated)));
    let first = Arc::new(authority(db.clone(), Arc::clone(&router)));
    first
        .select_current(Some((&old_descriptor, old.clone())), 10, 50)
        .await
        .expect("old provider");
    let binding = first.bind_authorized(&room, 11).await.expect("bind");
    first
        .select_current(Some((&new_descriptor, new.clone())), 20, 50)
        .await
        .expect("new provider");

    // A separate authority projects the same durable binding, as another
    // replica would. Give it separate SFU registry handles.
    let (_, old_replica) = provider_with_admin("wss://old.example.test/", Arc::clone(&old_admin));
    let (_, new_replica) = provider("wss://new.example.test/");
    let replica_router = Arc::new(SfuRouter::new(
        Some((*new_replica).clone()),
        Arc::new(NoDedicated),
    ));
    let replica = authority(db.clone(), replica_router);
    replica
        .recover(|record| {
            if record.descriptor.endpoint() == old_descriptor.endpoint() {
                Some(old_replica.clone())
            } else {
                Some(new_replica.clone())
            }
        })
        .await
        .expect("recover replica");
    let worker = {
        let first = first.clone();
        tokio::spawn(async move { first.drain_due(50).await })
    };
    tokio::time::timeout(Duration::from_secs(2), gate.entered.notified())
        .await
        .expect("delete issued");
    tokio::time::timeout(Duration::from_secs(2), async {
        // Same local projection and tenant DB writer both stay responsive.
        first
            .bind_authorized(&fresh, 51)
            .await
            .expect("unrelated admission");
        assert_eq!(
            replica
                .drain_due(51)
                .await
                .expect("competing drain")
                .attempted,
            0
        );
        assert!(!replica
            .end_confirmed(&binding, 51, BindingEndReason::Completed)
            .await
            .expect("competing end"));
        assert!(matches!(
            replica
                .bind_authorized_for_participants(
                    &room,
                    52,
                    &[Identity::from_jid(
                        "bob@example.test/device".parse().expect("jid")
                    )]
                )
                .await,
            Err(CallBindingAuthorityError::Store(
                CallBindingError::TerminationInProgress
            ))
        ));
    })
    .await
    .expect("provider must not hold the tenant writer or projection");
    gate.release.notify_one();
    let summary = worker.await.expect("worker").expect("drain");
    assert_eq!(summary.ended, 1);
    assert_eq!(old_admin.attempts(), 1);
    finish_terminal_cleanup(&db, binding.id).await;
    assert_ne!(
        replica
            .bind_authorized(&room, 53)
            .await
            .expect("successor")
            .id,
        binding.id
    );
}

#[tokio::test]
async fn ordinary_teardown_reservation_fences_admission_and_end_without_holding_writer() {
    let db = Database::in_memory("binding-held-teardown")
        .await
        .expect("db");
    let room = call("held-teardown@muc.example.test");
    let fresh = call("another-teardown@muc.example.test");
    let admin = Arc::new(DrainAdmin::new(room.clone(), false));
    admin.disappear();
    let gate = admin.pause_next_delete();
    let (descriptor, provider) = provider_with_admin("wss://example.test/", admin.clone());
    let router = Arc::new(SfuRouter::new(
        Some((*provider).clone()),
        Arc::new(NoDedicated),
    ));
    let first = Arc::new(authority(db.clone(), router.clone()));
    first
        .select_current(Some((&descriptor, provider.clone())), 10, 50)
        .await
        .expect("provider");
    let binding = first.bind_authorized(&room, 11).await.expect("bind");
    provider
        .reconciler
        .reconcile_active_calls(chrono::Duration::zero())
        .await;
    let intent = CallTeardownIntentLite {
        call_id: room.clone(),
        binding_id: Some(binding.id),
        target: TeardownTargetLite::Room,
        generation: None,
        room_sid: None,
        occupant_session: None,
        unbound_occupant: UnboundOccupantPolicy::Keep,
        session: None,
    };
    let intent_id = persist_intent(&db, &intent).await;
    let worker = {
        let first = first.clone();
        let intent = intent.clone();
        let intent_id = intent_id.clone();
        tokio::spawn(async move { first.execute_teardown_for_intent(&intent, &intent_id).await })
    };
    tokio::time::timeout(Duration::from_secs(2), gate.entered.notified())
        .await
        .expect("delete issued");
    tokio::time::timeout(Duration::from_secs(2), async {
        first
            .bind_authorized(&fresh, 12)
            .await
            .expect("unrelated admission");
        assert!(matches!(
            first.execute_teardown_for_intent(&intent, &intent_id).await,
            Err(CallBindingAuthorityError::ProviderOperationBusy)
        ));
        assert!(!first
            .end_confirmed(&binding, 12, BindingEndReason::Completed)
            .await
            .expect("competing end"));
        assert!(matches!(
            first
                .bind_authorized_for_participants(
                    &room,
                    13,
                    &[Identity::from_jid(
                        "bob@example.test/device".parse().expect("jid")
                    )]
                )
                .await,
            Err(CallBindingAuthorityError::Store(
                CallBindingError::TerminationInProgress
            ))
        ));
    })
    .await
    .expect("provider must not hold the tenant writer or projection");
    gate.release.notify_one();
    assert_eq!(
        worker.await.expect("worker").expect("teardown"),
        TeardownExecution::Executed
    );
    assert_eq!(
        first
            .bind_authorized(&room, 14)
            .await
            .expect("admission reopened")
            .id,
        binding.id
    );
}

#[tokio::test]
async fn uncertain_participant_removal_fences_only_its_subject_across_authorities() {
    let db = Database::in_memory("binding-participant-scoped-fence")
        .await
        .expect("db");
    let room = call("participant-fence@muc.example.test");
    let alice = Identity::from_jid("alice@example.test/device".parse().expect("jid"));
    let bob = Identity::from_jid("bob@example.test/device".parse().expect("jid"));
    let admin = Arc::new(DrainAdmin::new(room.clone(), false));
    let gate = admin.pause_next_failed_remove();
    let (descriptor, provider) = provider_with_admin("wss://example.test/", admin.clone());
    let router = Arc::new(SfuRouter::new(
        Some((*provider).clone()),
        Arc::new(NoDedicated),
    ));
    let first = Arc::new(authority(db.clone(), router));
    first
        .select_current(Some((&descriptor, provider)), 10, 50)
        .await
        .expect("provider");
    let binding = first.bind_authorized(&room, 11).await.expect("binding");
    admin.attribute_to(binding.id);
    let (_descriptor, other_provider) = provider_with_admin("wss://example.test/", admin.clone());
    let other_router = Arc::new(SfuRouter::new(
        Some((*other_provider).clone()),
        Arc::new(NoDedicated),
    ));
    let replica = authority(db.clone(), other_router);
    replica
        .recover(|_| Some(other_provider.clone()))
        .await
        .expect("replica recovery");
    let intent = CallTeardownIntentLite {
        call_id: room.clone(),
        binding_id: Some(binding.id),
        target: TeardownTargetLite::Participant {
            identity: alice.clone(),
            participant_sid: None,
        },
        generation: None,
        room_sid: None,
        occupant_session: None,
        unbound_occupant: UnboundOccupantPolicy::Keep,
        session: None,
    };
    let intent_id = persist_intent(&db, &intent).await;
    let worker = {
        let first = first.clone();
        let intent = intent.clone();
        let intent_id = intent_id.clone();
        tokio::spawn(async move { first.execute_teardown_for_intent(&intent, &intent_id).await })
    };
    tokio::time::timeout(Duration::from_secs(2), gate.entered.notified())
        .await
        .expect("removal issued");
    tokio::time::timeout(Duration::from_secs(2), async {
        assert_eq!(
            replica
                .admit_exact_for_participants(
                    &room,
                    binding.id,
                    12,
                    fixture_admission(&room, std::slice::from_ref(&bob))
                )
                .await
                .expect("Bob not fenced")
                .expect("incumbent")
                .id,
            binding.id
        );
        assert_eq!(
            replica
                .publish_non_token_for_participants(
                    &room,
                    binding.id,
                    13,
                    std::slice::from_ref(&bob),
                    || { Some("token") }
                )
                .await
                .expect("Bob publication"),
            Some("token")
        );
        assert!(matches!(
            replica
                .admit_exact_for_participants(
                    &room,
                    binding.id,
                    14,
                    fixture_admission(&room, std::slice::from_ref(&alice))
                )
                .await,
            Err(CallBindingAuthorityError::Store(
                CallBindingError::TerminationInProgress
            ))
        ));
        assert!(matches!(
            replica
                .publish_non_token_for_participants::<()>(
                    &room,
                    binding.id,
                    14,
                    &[bob.clone(), alice.clone()],
                    || panic!("Alice must not be published")
                )
                .await,
            Err(CallBindingAuthorityError::Store(
                CallBindingError::TerminationInProgress
            ))
        ));
        assert!(matches!(
            replica.bind_authorized(&room, 15).await,
            Err(CallBindingAuthorityError::Store(
                CallBindingError::TerminationInProgress
            ))
        ));
        assert!(!replica
            .end_confirmed(&binding, 16, BindingEndReason::Completed)
            .await
            .expect("end fence"));
    })
    .await
    .expect("no DB lock during RPC");
    gate.release.notify_one();
    assert!(matches!(
        worker.await.expect("worker"),
        Err(CallBindingAuthorityError::Provider(
            SfuError::AdminCallFailed { .. }
        ))
    ));
    assert_eq!(
        replica
            .admit_existing_for_participants(
                &room,
                17,
                fixture_admission(&room, std::slice::from_ref(&bob))
            )
            .await
            .expect("Bob admitted during quarantine")
            .expect("binding")
            .id,
        binding.id
    );
    assert!(!replica
        .settle_abandoned_teardown(&room, binding.id, &intent_id)
        .await
        .expect("uncertain operation still fenced"));
    let conn = db.guard().await.expect("db");
    conn.execute(
        "UPDATE call_sfu_bindings SET provider_retry_after_ms=0 WHERE binding_id=?",
        waddle_server::db_params![binding.id.to_string()],
    )
    .await
    .expect("settlement elapsed");
    drop(conn);
    assert!(replica
        .settle_abandoned_teardown(&room, binding.id, &intent_id)
        .await
        .expect("settled exact operation"));
    assert_eq!(
        replica
            .admit_exact_for_participants(
                &room,
                binding.id,
                18,
                fixture_admission(&room, std::slice::from_ref(&alice))
            )
            .await
            .expect("Alice reopens")
            .expect("binding")
            .id,
        binding.id
    );
}

#[tokio::test]
async fn abandoned_ordinary_operation_remains_fenced_until_exact_intent_settlement() {
    let db = Database::in_memory("binding-abandoned-teardown")
        .await
        .expect("db");
    let room = call("abandoned@muc.example.test");
    let admin = Arc::new(DrainAdmin::new(room.clone(), false));
    admin.disappear();
    let gate = admin.pause_next_delete();
    let (descriptor, provider) = provider_with_admin("wss://example.test/", admin.clone());
    let router = Arc::new(SfuRouter::new(
        Some((*provider).clone()),
        Arc::new(NoDedicated),
    ));
    let authority = Arc::new(authority(db.clone(), router));
    authority
        .select_current(Some((&descriptor, provider.clone())), 10, 50)
        .await
        .expect("provider");
    let binding = authority.bind_authorized(&room, 11).await.expect("bind");
    provider
        .reconciler
        .reconcile_active_calls(chrono::Duration::zero())
        .await;
    let intent = CallTeardownIntentLite {
        call_id: room.clone(),
        binding_id: Some(binding.id),
        target: TeardownTargetLite::Room,
        generation: None,
        room_sid: None,
        occupant_session: None,
        unbound_occupant: UnboundOccupantPolicy::Keep,
        session: None,
    };
    let intent_id = persist_intent(&db, &intent).await;
    // A distinct row for another operation cannot release the first one's
    // reservation. Avoid queued deduplication by using another target.
    let mut unrelated = intent.clone();
    unrelated.target = TeardownTargetLite::Participant {
        identity: Identity::from_jid("alice@example.test/device".parse().expect("jid")),
        participant_sid: None,
    };
    let unrelated_id = persist_intent(&db, &unrelated).await;
    let worker = {
        let authority = authority.clone();
        let intent = intent.clone();
        let intent_id = intent_id.clone();
        tokio::spawn(async move {
            authority
                .execute_teardown_for_intent(&intent, &intent_id)
                .await
        })
    };
    tokio::time::timeout(Duration::from_secs(2), gate.entered.notified())
        .await
        .expect("provider started");
    worker.abort();
    assert!(worker.await.expect_err("canceled worker").is_cancelled());
    assert!(!authority
        .settle_abandoned_teardown(&room, binding.id, &intent_id)
        .await
        .expect("in quarantine"));
    // The other intent is absent from the reservation and may be discarded,
    // but the binding must remain fenced.
    assert!(authority
        .settle_abandoned_teardown(&room, binding.id, &unrelated_id)
        .await
        .expect("unrelated discard"));
    assert!(matches!(
        authority.bind_authorized(&room, 12).await,
        Err(CallBindingAuthorityError::Store(
            CallBindingError::TerminationInProgress
        ))
    ));

    // Model elapsed settlement time without sleeping for two minutes.
    let conn = db.guard().await.expect("db");
    conn.execute(
        "UPDATE call_sfu_bindings SET provider_retry_after_ms=0 WHERE binding_id=?",
        waddle_server::db_params![binding.id.to_string()],
    )
    .await
    .expect("settlement elapsed");
    assert!(matches!(
        authority
            .execute_teardown_for_intent(&unrelated, &unrelated_id)
            .await,
        Err(CallBindingAuthorityError::ProviderOperationBusy)
    ));
    assert!(
        matches!(
            authority.bind_authorized(&room, 13).await,
            Err(CallBindingAuthorityError::Store(
                CallBindingError::TerminationInProgress
            ))
        ),
        "expiry alone cannot release the binding"
    );
    assert!(authority
        .settle_abandoned_teardown(&room, binding.id, &intent_id)
        .await
        .expect("exact abandonment"));
    assert_eq!(
        authority
            .bind_authorized(&room, 14)
            .await
            .expect("reopened admission")
            .id,
        binding.id
    );
}

#[tokio::test]
async fn direct_end_notice_cannot_publish_after_successor_admission() {
    let db = Database::in_memory("binding-notice").await.expect("db");
    let room = call("alice@example.test::direct-session");
    let (descriptor, provider) = provider("wss://example.test/");
    let router = Arc::new(SfuRouter::new(
        Some((*provider).clone()),
        Arc::new(NoDedicated),
    ));
    let authority = authority(db, router);
    authority
        .select_current(Some((&descriptor, provider)), 10, 50)
        .await
        .expect("provider");
    let binding = authority.bind_authorized(&room, 11).await.expect("bind");
    assert!(authority
        .end_confirmed(&binding, 20, BindingEndReason::SfuDrained)
        .await
        .expect("end"));
    let terminal = authority
        .binding(&room, binding.id)
        .await
        .expect("lookup")
        .expect("record");
    let published = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&published);
    assert!(authority
        .with_terminal_direct_notice(&terminal, move || {
            counted.fetch_add(1, Ordering::SeqCst);
        })
        .await
        .expect("notice"));
    let next = authority
        .bind_authorized(&room, 21)
        .await
        .expect("successor");
    assert_ne!(next.id, binding.id);
    let counted = Arc::clone(&published);
    assert!(!authority
        .with_terminal_direct_notice(&terminal, move || {
            counted.fetch_add(1, Ordering::SeqCst);
        })
        .await
        .expect("fenced"));
    assert_eq!(published.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn unavailable_drain_executor_does_not_create_an_uncertain_operation() {
    for confirm_destroyed in [false, true] {
        let db = Database::in_memory("binding-missing-drain-executor")
            .await
            .expect("db");
        let room = call("missing@muc.example.test");
        let old_admin = Arc::new(DrainAdmin::new(room.clone(), false));
        let (old_descriptor, old) =
            provider_with_admin("wss://old.example.test/", old_admin.clone());
        let (new_descriptor, new) = provider("wss://new.example.test/");
        let writer = authority(
            db.clone(),
            Arc::new(SfuRouter::new(Some((*new).clone()), Arc::new(NoDedicated))),
        );
        writer
            .select_current(Some((&old_descriptor, old.clone())), 10, 50)
            .await
            .expect("select old");
        let binding = writer.bind_authorized(&room, 11).await.expect("bind");
        writer
            .select_current(Some((&new_descriptor, new.clone())), 20, 50)
            .await
            .expect("select replacement");
        // A restarted replica has only the accepting provider, not the
        // retained credentials needed to construct the old executor.
        let replica = authority(
            db.clone(),
            Arc::new(SfuRouter::new(Some((*new).clone()), Arc::new(NoDedicated))),
        );
        replica
            .recover(|record| {
                (record.descriptor.endpoint() == new_descriptor.endpoint()).then(|| new.clone())
            })
            .await
            .expect("recover only new provider");

        let pending = replica.drain_due(50).await.expect("missing executor");
        assert_eq!(pending.pending, 1);
        assert_eq!(pending.attempted, 0);
        assert_eq!(old_admin.attempts(), 0);
        assert_eq!(provider_retry_after(&db, binding.id).await, 0);
        let conn = db.guard().await.expect("database");
        let mut rows = conn
            .query(
                "SELECT provider_operation_token FROM call_sfu_bindings WHERE binding_id=?",
                waddle_server::db_params![binding.id.to_string()],
            )
            .await
            .expect("query token");
        assert!(rows
            .next()
            .await
            .expect("query row")
            .expect("binding row")
            .get::<Option<String>>(0)
            .expect("operation token")
            .is_none());
        drop(rows);
        drop(conn);
        assert!(matches!(
            replica.bind_authorized(&room, 51).await,
            Err(CallBindingAuthorityError::Store(
                CallBindingError::TerminationInProgress
            ))
        ));

        let ended = if confirm_destroyed {
            replica
                .drain_due_with_confirmed_absent(51, &std::collections::HashSet::from([binding.id]))
                .await
                .expect("operator-confirmed absence")
        } else {
            replica
                .recover(|record| {
                    if record.descriptor.endpoint() == old_descriptor.endpoint() {
                        Some(old.clone())
                    } else {
                        Some(new.clone())
                    }
                })
                .await
                .expect("restore retained executor");
            replica.drain_due(51).await.expect("immediate retry")
        };
        assert_eq!(ended.ended, 1);
        assert_eq!(old_admin.attempts(), usize::from(!confirm_destroyed));
    }
}

#[tokio::test]
async fn detached_maintenance_checks_attachment_before_querying_closed_database() {
    let db = Database::in_memory("binding-detached-maintenance")
        .await
        .expect("db");
    let (_, provider) = provider("wss://example.test/");
    let authority = authority(
        db.clone(),
        Arc::new(SfuRouter::new(
            Some((*provider).clone()),
            Arc::new(NoDedicated),
        )),
    );
    authority.detach().await;
    db.close().await.expect("close tenant database");
    assert!(matches!(
        authority.drain_due(50).await,
        Err(CallBindingAuthorityError::Detached)
    ));
    assert!(matches!(
        authority.reconcile_media_bindings(50).await,
        Err(CallBindingAuthorityError::Detached)
    ));
}

/// ADR-0023 decision 8: replicas share only the tenant's database, so the
/// room limit is counted where the binding is written.
#[tokio::test]
async fn simultaneous_starts_on_two_replicas_cannot_exceed_the_room_limit() {
    let db = Database::in_memory("binding-room-limit").await.expect("db");
    let mut replicas = Vec::new();
    for _ in 0..2 {
        let (descriptor, handle) = provider("wss://provider.example.test/");
        let router = Arc::new(SfuRouter::new(
            Some((*handle).clone()),
            Arc::new(NoDedicated),
        ));
        let replica = authority(db.clone(), router);
        replica
            .select_current(Some((&descriptor, handle)), 10, 50)
            .await
            .expect("select");
        replicas.push(replica);
    }
    let starter = AuditActor::Service(AuditService::SignalingCleanup);
    let start = |replica: usize, room: &str, now_ms: i64| {
        let (replica, room, starter) = (&replicas[replica], call(room), &starter);
        async move {
            replica
                .bind_authorized_with_actor(
                    &room,
                    now_ms,
                    fixture_admission(&room, &[]),
                    starter,
                    Some(2),
                )
                .await
        }
    };

    let starts = futures::future::join_all(
        (0..6).map(|n| start(n % 2, &format!("room-{n}@muc.example.test"), 11)),
    )
    .await;
    let (started, refused): (Vec<_>, Vec<_>) = starts.into_iter().partition(Result::is_ok);
    assert_eq!(started.len(), 2);
    assert_eq!(refused.len(), 4);
    for refusal in refused {
        assert!(matches!(
            refusal,
            Err(CallBindingAuthorityError::Store(
                CallBindingError::RoomLimit { limit: 2 }
            ))
        ));
    }

    // A call already in progress is not a new room, on either replica.
    let incumbent = started[0].as_ref().expect("started").clone();
    for replica in 0..2 {
        let again = start(replica, incumbent.call_id.as_str(), 12)
            .await
            .expect("incumbent");
        assert_eq!(again.id, incumbent.id);
    }

    // An ended call frees its slot for the other replica.
    assert!(replicas[0]
        .end_confirmed(&incumbent, 20, BindingEndReason::Completed)
        .await
        .expect("end"));
    start(1, "successor@muc.example.test", 21)
        .await
        .expect("freed slot");
    assert!(start(0, "one-too-many@muc.example.test", 22).await.is_err());
}

/// Two replicas of one tenant, sharing its database and its SFU.
async fn two_replicas(db: &Database) -> [CallBindingAuthority; 2] {
    let (descriptor, service) = provider("wss://provider.example.test/");
    let replicas = [(); 2].map(|()| {
        authority(
            db.clone(),
            Arc::new(SfuRouter::new(
                Some((*service).clone()),
                Arc::new(NoDedicated),
            )),
        )
    });
    for replica in &replicas {
        replica
            .select_current(Some((&descriptor, Arc::clone(&service))), 10, 50)
            .await
            .expect("select");
    }
    replicas
}

/// Start the call of `room` for a tenant allowed one call at a time.
async fn start_only_call(
    replica: &CallBindingAuthority,
    room: &CallId,
    now_ms: i64,
) -> Result<CallBinding, CallBindingAuthorityError> {
    replica
        .bind_authorized_with_actor(
            room,
            now_ms,
            fixture_admission(room, &[]),
            &AuditActor::Service(AuditService::SignalingCleanup),
            Some(1),
        )
        .await
}

fn refused_by_the_room_limit(start: Result<CallBinding, CallBindingAuthorityError>) -> bool {
    matches!(
        start,
        Err(CallBindingAuthorityError::Store(
            CallBindingError::RoomLimit { limit: 1 }
        ))
    )
}

#[tokio::test]
async fn a_failed_start_ends_its_call_only_while_nobody_else_was_admitted() {
    let db = Database::in_memory("binding-failed-start")
        .await
        .expect("db");
    let [starter, other] = two_replicas(&db).await;
    let (room, next) = (call("room@muc.example.test"), call("next@muc.example.test"));

    // Alone: the slot is free at once, on the other replica too.
    let failed = start_only_call(&starter, &room, 11).await.expect("start");
    assert!(starter.end_unpublished(&failed, 12).await.expect("end"));
    assert!(!starter.end_unpublished(&failed, 13).await.expect("again"));
    let second = start_only_call(&other, &next, 14).await.expect("free slot");

    // Somebody was let in on the other replica in the meantime.
    starter
        .admit_existing(&next, 15)
        .await
        .expect("admit")
        .expect("running call");
    assert!(!other.end_unpublished(&second, 16).await.expect("kept"));
    let kept = starter.binding(&next, second.id).await.expect("read");
    assert!(kept.expect("record").end.is_none());
    assert!(refused_by_the_room_limit(
        start_only_call(&starter, &room, 17).await
    ));
}

#[tokio::test]
async fn a_call_nobody_joined_stops_counting_after_two_minutes_and_counts_again_once_joined() {
    let db = Database::in_memory("binding-unjoined").await.expect("db");
    let [starter, other] = two_replicas(&db).await;
    let room_name = "room@muc.example.test";
    let [room, next, last] =
        [room_name, "next@muc.example.test", "last@muc.example.test"].map(call);
    let alice = member("alice@example.test", Some(room_name));

    let unjoined = start_only_call(&starter, &room, 11).await.expect("start");
    // Two minutes run from the latest join token, not from the start.
    assert_eq!(
        take_seat(&starter, &unjoined, 50_000, &[alice.clone()], None).await,
        Ok(())
    );
    assert!(refused_by_the_room_limit(
        start_only_call(&other, &next, 169_999).await
    ));
    let second = start_only_call(&other, &next, 170_000)
        .await
        .expect("the unjoined call no longer counts");

    // Alice joins on the token she still holds: her call was not ended.
    let media = ObservedCallSids {
        binding_id: Some(unjoined.id),
        room_sid: Some(RoomSid::try_new("room-sid").expect("room SID")),
        participant_sid: Some(ParticipantSid::try_new("alice-sid").expect("participant SID")),
        media_generation: None,
        observed_event_at: None,
    };
    assert_eq!(
        starter
            .observe_join_without_credential(&room, unjoined.id, &alice.identity, &media, 170_001)
            .await
            .expect("join"),
        ParticipantObservation::Applied
    );
    assert!(other
        .end_confirmed(&second, 170_002, BindingEndReason::Completed)
        .await
        .expect("end the second call"));
    assert!(refused_by_the_room_limit(
        start_only_call(&other, &last, 900_000).await
    ));
}

fn member(account: &str, room: Option<&str>) -> AuthorizedParticipant {
    AuthorizedParticipant {
        identity: Identity::from_jid(format!("{account}/device").parse().expect("jid")),
        generation: None,
        subject: CallParticipant::Member(AccountSubject {
            account: account.parse().expect("account"),
            tenant: TenantId::parse("example.test").expect("tenant"),
            room_occupant: room.map(|room| RoomOccupant {
                room: room.parse().expect("room"),
                occupant_id: OccupantId::new(format!("{account}-occupant")),
            }),
        }),
        media_access: waddle_sfu::MediaAccess::Publisher,
    }
}

/// Ask `replica` for a seat and report what the publication was told.
async fn take_seat(
    replica: &CallBindingAuthority,
    binding: &CallBinding,
    now_ms: i64,
    admissions: &[AuthorizedParticipant],
    participant_limit: Option<u32>,
) -> Result<(), CallsDenial> {
    let identities: Vec<Identity> = admissions
        .iter()
        .map(|admission| admission.identity.clone())
        .collect();
    replica
        .publish_within_participant_limit(
            &binding.call_id,
            binding.id,
            now_ms,
            fixture_admission(&binding.call_id, &identities),
            TokenAdmissions {
                subjects: admissions,
                participant_limit,
            },
            Some,
        )
        .await
        .expect("publish")
        .expect("current binding")
}

/// ADR-0023 decision 8: the participant limit is counted from the owning
/// tenant's database, which is what the replicas share.
#[tokio::test]
async fn a_rooms_seats_are_counted_across_replicas_and_freed_by_leaving_or_never_joining() {
    let db = Database::in_memory("binding-seats").await.expect("db");
    let room_name = "room@muc.example.test";
    let room = call(room_name);
    let (descriptor, service) = provider("wss://provider.example.test/");
    let replica_for = || {
        authority(
            db.clone(),
            Arc::new(SfuRouter::new(
                Some((*service).clone()),
                Arc::new(NoDedicated),
            )),
        )
    };
    let (owner, replica) = (replica_for(), replica_for());
    owner
        .select_current(Some((&descriptor, Arc::clone(&service))), 10, 50)
        .await
        .expect("select");
    let binding = owner.bind_authorized(&room, 11).await.expect("start");
    replica
        .recover(|_| Some(Arc::clone(&service)))
        .await
        .expect("replica recover");
    let [alice, bob, carol, dave] = ["alice", "bob", "carol", "dave"]
        .map(|name| member(&format!("{name}@example.test"), Some(room_name)));
    let full = Err(CallsDenial::ParticipantLimit { limit: 2 });
    let seat = |replica, now_ms, who: &AuthorizedParticipant| {
        let who = who.clone();
        let binding = &binding;
        async move { take_seat(replica, binding, now_ms, &[who], Some(2)).await }
    };

    assert_eq!(seat(&owner, 12, &alice).await, Ok(()));
    assert_eq!(seat(&replica, 13, &bob).await, Ok(()));
    assert_eq!(seat(&owner, 14, &carol).await, full);
    assert_eq!(seat(&replica, 14, &carol).await, full);
    // A participant who already holds a seat may be minted again.
    assert_eq!(seat(&replica, 15, &alice).await, Ok(()));

    // Bob joins and leaves: his seat is free on the other replica.
    let bob_media = ObservedCallSids {
        binding_id: Some(binding.id),
        room_sid: Some(RoomSid::try_new("room-sid").expect("room SID")),
        participant_sid: Some(ParticipantSid::try_new("bob-sid").expect("participant SID")),
        media_generation: None,
        observed_event_at: None,
    };
    assert_eq!(
        replica
            .observe_join_without_credential(&room, binding.id, &bob.identity, &bob_media, 16)
            .await
            .expect("join"),
        ParticipantObservation::Applied
    );
    assert_eq!(seat(&owner, 17, &carol).await, full);
    assert_eq!(
        replica
            .observe_participant_left(
                &room,
                binding.id,
                &bob.identity,
                &bob_media,
                18,
                ParticipantLeaveReason::Left,
            )
            .await
            .expect("leave"),
        ParticipantObservation::Applied
    );
    assert_eq!(seat(&owner, 19, &carol).await, Ok(()));
    assert_eq!(seat(&replica, 20, &dave).await, full);

    // Alice never joined: two minutes after her last token her seat lapses.
    // Carol's later admission still holds hers.
    assert_eq!(seat(&replica, 120_014, &dave).await, full);
    assert_eq!(seat(&replica, 120_016, &dave).await, Ok(()));
    assert_eq!(seat(&owner, 120_017, &alice).await, full);

    // No limit, no count.
    assert_eq!(
        take_seat(&owner, &binding, 120_018, &[alice], None).await,
        Ok(())
    );
}

#[tokio::test]
async fn a_one_to_one_call_is_not_seat_counted_when_the_invite_moves_to_another_device() {
    let db = Database::in_memory("binding-direct-seats")
        .await
        .expect("db");
    let room = call("alice@example.test::direct-session");
    let (descriptor, service) = provider("wss://provider.example.test/");
    let authority = authority(
        db,
        Arc::new(SfuRouter::new(
            Some((*service).clone()),
            Arc::new(NoDedicated),
        )),
    );
    authority
        .select_current(Some((&descriptor, service)), 10, 50)
        .await
        .expect("select");
    let binding = authority.bind_authorized(&room, 11).await.expect("start");
    let alice = member("alice@example.test", None);
    let bob = member("bob@example.test", None);
    let mut bob_tablet = bob.clone();
    bob_tablet.identity = Identity::from_jid("bob@example.test/tablet".parse().expect("jid"));

    assert_eq!(
        take_seat(&authority, &binding, 12, &[alice.clone(), bob], Some(2)).await,
        Ok(())
    );
    assert_eq!(
        take_seat(&authority, &binding, 13, &[alice, bob_tablet], Some(2)).await,
        Ok(())
    );
}

/// A room at limit 2 with bob's admission holding one seat, for the seat a
/// test gives alice. Returns what the test needs to ask for the last seat.
async fn room_with_one_seat_left(
    name: &str,
) -> (CallBindingAuthority, CallBinding, AuthorizedParticipant) {
    let db = Database::in_memory(name).await.expect("db");
    let room_name = "room@muc.example.test";
    let (descriptor, service) = provider("wss://provider.example.test/");
    let authority = authority(
        db,
        Arc::new(SfuRouter::new(
            Some((*service).clone()),
            Arc::new(NoDedicated),
        )),
    );
    authority
        .select_current(Some((&descriptor, service)), 10, 50)
        .await
        .expect("select");
    let binding = authority
        .bind_authorized(&call(room_name), 11)
        .await
        .expect("start");
    let bob = member("bob@example.test", Some(room_name));
    assert_eq!(
        take_seat(&authority, &binding, 12, &[bob], Some(2)).await,
        Ok(())
    );
    (
        authority,
        binding,
        member("carol@example.test", Some(room_name)),
    )
}

fn media(binding: &CallBinding, participant_sid: &str) -> ObservedCallSids {
    ObservedCallSids {
        binding_id: Some(binding.id),
        room_sid: Some(RoomSid::try_new("room-sid").expect("room SID")),
        participant_sid: Some(ParticipantSid::try_new(participant_sid).expect("participant SID")),
        media_generation: None,
        observed_event_at: None,
    }
}

/// A departure of the session a participant had before rejoining says
/// nothing about the token they hold now.
#[tokio::test]
async fn a_late_departure_of_an_earlier_session_does_not_free_the_rejoining_participants_seat() {
    let (authority, binding, carol) = room_with_one_seat_left("binding-seat-generation").await;
    let room = binding.call_id.clone();
    let mut alice = member("alice@example.test", Some("room@muc.example.test"));
    alice.generation = Some(waddle_xmpp_core::OccupancySessionGeneration::mint());
    let mut first_session = media(&binding, "alice-first-sid");
    first_session.media_generation = alice.generation;
    assert_eq!(
        take_seat(&authority, &binding, 13, &[alice.clone()], Some(2)).await,
        Ok(())
    );
    assert_eq!(
        authority
            .observe_join_without_credential(&room, binding.id, &alice.identity, &first_session, 14)
            .await
            .expect("join"),
        ParticipantObservation::Applied
    );

    // Alice rejoins the room and is given a token for her new session; the
    // old session's departure arrives afterwards.
    alice.generation = Some(waddle_xmpp_core::OccupancySessionGeneration::mint());
    assert_eq!(
        take_seat(&authority, &binding, 15, &[alice.clone()], Some(2)).await,
        Ok(())
    );
    assert_eq!(
        authority
            .observe_participant_left(
                &room,
                binding.id,
                &alice.identity,
                &first_session,
                16,
                ParticipantLeaveReason::Left,
            )
            .await
            .expect("earlier session leaves"),
        ParticipantObservation::HistoricalDeparture
    );

    assert_eq!(
        take_seat(&authority, &binding, 17, &[carol], Some(2)).await,
        Err(CallsDenial::ParticipantLimit { limit: 2 })
    );
}

/// A join receipt the server could not order is not an accepted join: it
/// holds a seat for the pending window, not for the rest of the call.
#[tokio::test]
async fn an_unresolved_join_receipt_holds_a_seat_only_for_the_pending_window() {
    let (authority, binding, carol) = room_with_one_seat_left("binding-seat-receipt").await;
    let room = binding.call_id.clone();
    let alice = member("alice@example.test", Some("room@muc.example.test"));
    assert_eq!(
        take_seat(
            &authority,
            &binding,
            13,
            std::slice::from_ref(&alice),
            Some(2)
        )
        .await,
        Ok(())
    );
    let (first, second) = (
        media(&binding, "alice-first-sid"),
        media(&binding, "alice-second-sid"),
    );
    assert_eq!(
        authority
            .observe_join_without_credential(&room, binding.id, &alice.identity, &first, 14)
            .await
            .expect("join"),
        ParticipantObservation::Applied
    );
    assert_eq!(
        authority
            .observe_join_without_credential(&room, binding.id, &alice.identity, &second, 15)
            .await
            .expect("unordered second join"),
        ParticipantObservation::Ambiguous
    );
    authority
        .observe_participant_left(
            &room,
            binding.id,
            &alice.identity,
            &first,
            16,
            ParticipantLeaveReason::Left,
        )
        .await
        .expect("first session leaves");

    let full = Err(CallsDenial::ParticipantLimit { limit: 2 });
    // Bob renews his token so that his seat outlasts the receipt.
    let bob = member("bob@example.test", Some("room@muc.example.test"));
    assert_eq!(
        take_seat(&authority, &binding, 60_000, &[bob], Some(2)).await,
        Ok(())
    );
    assert_eq!(
        take_seat(
            &authority,
            &binding,
            120_014,
            std::slice::from_ref(&carol),
            Some(2)
        )
        .await,
        full
    );
    assert_eq!(
        take_seat(&authority, &binding, 120_016, &[carol], Some(2)).await,
        Ok(())
    );
}

#[tokio::test]
async fn direct_identity_cannot_be_reused_while_its_unfenced_ejection_is_outstanding() {
    let db = Database::in_memory("direct-departure-custody")
        .await
        .expect("db");
    let direct = call("alice@example.test::hold");
    let admin = Arc::new(DrainAdmin::new(direct.clone(), false));
    let (descriptor, provider) = provider_with_admin("wss://calls.example.test/", admin);
    let router = Arc::new(SfuRouter::new(
        Some((*provider).clone()),
        Arc::new(NoDedicated),
    ));
    let authority = authority(db.clone(), router);
    authority
        .select_current(Some((&descriptor, provider)), 10, 50)
        .await
        .expect("provider");
    let binding = authority.bind_authorized(&direct, 11).await.expect("bind");
    let alice = Identity::from_jid("alice@example.test/desktop".parse().expect("Alice"));
    let intent = CallTeardownIntentLite {
        call_id: direct.clone(),
        binding_id: Some(binding.id),
        target: TeardownTargetLite::Participant {
            identity: alice.clone(),
            participant_sid: None,
        },
        generation: None,
        room_sid: None,
        occupant_session: None,
        unbound_occupant: UnboundOccupantPolicy::Keep,
        session: None,
    };
    let id = persist_intent(&db, &intent).await;
    let store = CallTeardownOutboxStore::try_new(db).await.expect("store");
    let identities = std::slice::from_ref(&alice);
    assert!(matches!(
        authority
            .bind_authorized_for_participants(&direct, 12, identities)
            .await,
        Err(CallBindingAuthorityError::Store(
            CallBindingError::TerminationInProgress
        ))
    ));
    let claimed = store.claim_due(1).await.expect("claim").pop().expect("row");
    assert_eq!(claimed.intent_id, id);
    assert!(matches!(
        authority
            .bind_authorized_for_participants(&direct, 13, identities)
            .await,
        Err(CallBindingAuthorityError::Store(
            CallBindingError::TerminationInProgress
        ))
    ));
    assert!(store.mark_done(&claimed).await.expect("settle"));
    authority
        .bind_authorized_for_participants(&direct, 14, identities)
        .await
        .expect("settled");
}

fn fixture_admission<'a>(call: &CallId, identities: &'a [Identity]) -> AdmissionRequest<'a> {
    let gate = match CallRoomOwner::parse(call.as_str()) {
        Some(CallRoomOwner::MucRoom(_)) => AdmissionGate::Room(AccountStanding::Moderator),
        _ => AdmissionGate::Direct,
    };
    AdmissionRequest { identities, gate }
}
