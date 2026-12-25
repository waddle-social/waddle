//! Production routing, audit and device delivery for the room mute command.

mod locking;
pub(super) mod races;
pub(super) mod removal;
pub(super) mod waiting_room;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use jid::{FullJid, Jid};
use tokio::sync::Notify;
use waddle_server::audit_trail::{
    AuditActor, AuditRecord, AuditTrailStore, CallAuditEvent, CallParticipant, RoomOccupant, SfuId,
};
use waddle_server::call_binding::{CallBinding, ProviderDescriptor};
use waddle_server::call_waiting_room::{AccountStanding, AdmissionGate, AdmissionRequest};
use waddle_server::db::Database;
use waddle_sfu::{
    AdminCallSite, ApiKey, ApiSecret, CallBindingId, CallId, Identity, ListedRoom, LiveKitAdmin,
    LiveKitSfu, ParticipantPublications, RoomOccupancy, SfuConfig, SfuError, TenantSfu, TrackKind,
    TrackMuteOutcome, TrackPublication, TrackSid, TrackSource, TurnHost, TurnSharedSecret,
    WebsocketUrl,
};
use waddle_ws_test_support::WsXmppClient;
use waddle_xmpp::xep::xep0004::FromElement;
use waddle_xmpp::xep::xep0050::{Command, Note, NoteType, Status};
use waddle_xmpp::xep::xep0334::{has_hint, Hint};
use waddle_xmpp::xep::xep0421::generate_occupant_id;
use waddle_xmpp::xep::xep_waddle_call_notice::NS_WADDLE_CALL_NOTICE;
use xmpp_parsers::iq::Iq;
use xmpp_parsers::message::MessageType;
use xmpp_parsers::stanza_error::DefinedCondition;

use super::participant_notices::{
    assert_no_notice, full_jid, join_call, join_room, receive_body, room, Fixture,
};
use super::{audit_records, manifest, member, replacement_manifest, AdminFuture};
use super::{PROVIDER_URL, REPLACEMENT_SECRET, SECRET};
use crate::xep0050_call_mute_all_ws::{assert_error, execute};

#[derive(Default)]
pub(super) struct MuteAdmin {
    pub(super) occupancy: Mutex<Vec<waddle_sfu::LiveParticipant>>,
    pub(super) room_sid: Mutex<Option<waddle_sfu::RoomSid>>,
    pub(super) foreign: AtomicUsize,
    pub(super) removals: Mutex<Vec<Identity>>,
    pub(super) grant_updates: Mutex<Vec<Identity>>,
    pub(super) grant_updated: Notify,
    pub(super) inventory: Mutex<Vec<ParticipantPublications>>,
    pub(super) inventory_reads: AtomicUsize,
    fail_listing: AtomicBool,
    pause_snapshot: Mutex<Option<Arc<SnapshotPause>>>,
    pub(super) muted: Mutex<Vec<(FullJid, String)>>,
    pub(super) audit_database: OnceLock<Database>,
}

#[derive(Default)]
struct SnapshotPause {
    captured: Notify,
    resume: Notify,
}

impl MuteAdmin {
    fn pause_next_snapshot(&self) -> Arc<SnapshotPause> {
        let pause = Arc::new(SnapshotPause::default());
        *self.pause_snapshot.lock().expect("snapshot pause") = Some(Arc::clone(&pause));
        pause
    }
}

impl LiveKitAdmin for MuteAdmin {
    fn list_rooms(&self, _: AdminCallSite) -> AdminFuture<'_, Vec<ListedRoom>> {
        Box::pin(async {
            let participants = self.occupancy.lock().expect("occupancy");
            let foreign = self.foreign.load(Ordering::Relaxed);
            if participants.is_empty() && foreign == 0 {
                return Ok(Vec::new());
            }
            Ok(vec![ListedRoom {
                name: waddle_sfu::ListedRoomName::Waddle(
                    CallId::try_new(room().as_str()).expect("room"),
                ),
                sid: Some(
                    self.room_sid
                        .lock()
                        .expect("room SID")
                        .clone()
                        .unwrap_or_else(|| {
                            waddle_sfu::RoomSid::try_new("RM_removal").expect("room SID")
                        }),
                ),
                num_participants: Some((participants.len() + foreign) as u64),
            }])
        })
    }

    fn remove_participant<'a>(
        &'a self,
        _: AdminCallSite,
        _: &'a CallId,
        identity: &'a Identity,
    ) -> AdminFuture<'a, ()> {
        Box::pin(async move {
            self.removals
                .lock()
                .expect("removals")
                .push(identity.clone());
            self.occupancy
                .lock()
                .expect("occupancy")
                .retain(|p| &p.identity != identity);
            Ok(())
        })
    }

    fn delete_room<'a>(&'a self, _: AdminCallSite, _: &'a CallId) -> AdminFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn update_participant<'a>(
        &'a self,
        _: AdminCallSite,
        _: &'a CallId,
        identity: &'a Identity,
        _: waddle_sfu::MediaCapabilities,
    ) -> AdminFuture<'a, ()> {
        Box::pin(async move {
            self.grant_updates
                .lock()
                .expect("grant updates")
                .push(identity.clone());
            self.grant_updated.notify_one();
            Ok(())
        })
    }

    fn room_occupancy<'a>(
        &'a self,
        _: AdminCallSite,
        _: &'a CallId,
    ) -> AdminFuture<'a, RoomOccupancy> {
        Box::pin(async {
            Ok(RoomOccupancy {
                waddle: self.occupancy.lock().expect("occupancy").clone(),
                foreign: self.foreign.load(Ordering::Relaxed),
            })
        })
    }

    fn room_publications<'a>(
        &'a self,
        site: AdminCallSite,
        call: &'a CallId,
    ) -> AdminFuture<'a, Vec<ParticipantPublications>> {
        Box::pin(async move {
            assert_eq!(site, AdminCallSite::HostControl);
            assert_eq!(call.as_str(), room().as_str());
            self.inventory_reads.fetch_add(1, Ordering::Relaxed);
            if self.fail_listing.load(Ordering::Relaxed) {
                return Err(SfuError::AdminCallFailed {
                    status: 503,
                    body: String::new(),
                });
            }
            let snapshot = self.inventory.lock().expect("track listing").clone();
            let pause = self.pause_snapshot.lock().expect("snapshot pause").take();
            if let Some(pause) = pause {
                pause.captured.notify_one();
                pause.resume.notified().await;
            }
            Ok(snapshot)
        })
    }

    fn mute_published_track<'a>(
        &'a self,
        site: AdminCallSite,
        call: &'a CallId,
        identity: &'a Identity,
        track: &'a TrackSid,
    ) -> AdminFuture<'a, TrackMuteOutcome> {
        Box::pin(async move {
            assert_eq!(site, AdminCallSite::HostControl);
            assert_eq!(call.as_str(), room().as_str());
            let db = self.audit_database.get().expect("audit database");
            let records = mute_records(db, call).await;
            assert!(
                records.iter().any(|record| matches!(
                    record.event(),
                    CallAuditEvent::HostMuteAll { targets, .. } if targets.iter().any(|target| {
                        let exact_subject = match &target.subject {
                            CallParticipant::Member(subject) | CallParticipant::Visitor(subject) => {
                                subject.account == identity.as_jid().to_bare()
                            }
                            CallParticipant::Guest(subject) => &subject.temporary_jid == identity.as_jid(),
                        };
                        exact_subject && target.tracks.contains(track)
                    })
                )),
                "exact mute intent must commit before the provider request"
            );
            self.muted
                .lock()
                .expect("muted tracks")
                .push((identity.as_jid().clone(), track.as_str().to_owned()));
            let present =
                self.inventory
                    .lock()
                    .expect("track inventory")
                    .iter()
                    .any(|participant| {
                        &participant.identity == identity
                            && participant
                                .tracks
                                .iter()
                                .any(|publication| &publication.sid == track)
                    });
            match (present, track.as_str()) {
                (false, _) => Ok(TrackMuteOutcome::Missing),
                (_, "TR_failed") => Err(SfuError::AdminCallFailed {
                    status: 500,
                    body: String::new(),
                }),
                _ => Ok(TrackMuteOutcome::Applied),
            }
        })
    }
}

pub(super) fn mock_sfu(
    endpoint: &WebsocketUrl,
    api_key: &str,
    secret: &str,
) -> (Arc<TenantSfu>, Arc<MuteAdmin>) {
    let admin = Arc::new(MuteAdmin::default());
    let config = SfuConfig {
        api_key: ApiKey::new(api_key),
        api_secret: ApiSecret::from_text(secret).expect("fixture secret"),
        webhook_api_key: None,
        webhook_secret: ApiSecret::from_text(secret).expect("fixture secret"),
        ws_url: endpoint.clone(),
        turn_host: TurnHost::new("turn.example.test"),
        turn_tls_port: 443,
        turn_udp_port: 3478,
        turn_shared_secret: TurnSharedSecret::from_text("test-turn-secret"),
        token_ttl: chrono::Duration::minutes(1),
        turn_ttl: chrono::Duration::minutes(1),
    };
    let provider = Arc::new(TenantSfu::new(Arc::new(LiveKitSfu::with_admin(
        config,
        Arc::clone(&admin) as Arc<dyn LiveKitAdmin>,
    ))));
    (provider, admin)
}

pub(super) fn publisher(
    jid: &FullJid,
    binding: Option<CallBindingId>,
    tracks: Vec<TrackPublication>,
) -> ParticipantPublications {
    ParticipantPublications {
        identity: Identity::from_jid(jid.clone()),
        binding_id: binding,
        tracks,
    }
}

fn track(sid: &str, kind: TrackKind, source: TrackSource, muted: bool) -> TrackPublication {
    TrackPublication {
        sid: TrackSid::try_new(sid).expect("track SID"),
        kind,
        source,
        muted,
    }
}

pub(super) fn mic(sid: &str) -> TrackPublication {
    track(sid, TrackKind::Audio, TrackSource::Microphone, false)
}

async fn bind_dedicated(
    fixture: &Fixture,
    shared: &Arc<TenantSfu>,
    shared_descriptor: &ProviderDescriptor,
    host: &FullJid,
    call: &CallId,
) -> (CallBinding, Arc<MuteAdmin>) {
    let (_, authority) = fixture.manager.authorities().await.remove(0);
    let descriptor = ProviderDescriptor::dedicated(
        &replacement_manifest()
            .calls
            .expect("calls")
            .sfu
            .expect("dedicated SFU"),
    )
    .expect("dedicated descriptor");
    let (provider, admin) = mock_sfu(
        descriptor.endpoint(),
        descriptor.api_key(),
        REPLACEMENT_SECRET,
    );
    let now = waddle_server::time::now_ms();
    authority
        .select_current(
            Some((&descriptor, Arc::clone(&provider))),
            now,
            now + 60_000,
        )
        .await
        .expect("accept dedicated SFU");
    let subject = member(
        host,
        Some(RoomOccupant {
            room: room(),
            occupant_id: generate_occupant_id(
                &host.to_bare(),
                &room(),
                &fixture.state.deps.occupant_id_secret,
            ),
        }),
    );
    let binding = authority
        .bind_authorized_with_actor(
            call,
            now,
            AdmissionRequest {
                identities: &[Identity::from_jid(host.clone())],
                gate: AdmissionGate::Room(AccountStanding::Moderator),
            },
            &AuditActor::Participant(subject),
            None,
        )
        .await
        .expect("bind to dedicated SFU");
    authority
        .select_current(
            Some((shared_descriptor, Arc::clone(shared))),
            now,
            now + 60_000,
        )
        .await
        .expect("make shared SFU current again");
    assert_eq!(
        fixture
            .manager
            .router()
            .bound_sfu(call, binding.id)
            .expect("retained route")
            .endpoint(),
        descriptor.endpoint()
    );
    (binding, admin)
}

async fn exercise_mute_all(dedicated: bool) {
    let endpoint =
        WebsocketUrl::try_new(PROVIDER_URL.parse().expect("shared URL")).expect("endpoint");
    let key = ApiKey::new("fixture-shared-mute-key");
    let descriptor = ProviderDescriptor::shared(endpoint.clone(), &key).expect("shared descriptor");
    let (shared, shared_admin) = mock_sfu(&endpoint, key.as_str(), SECRET);
    let fixture =
        Fixture::with_provider(&manifest(true), descriptor.clone(), Arc::clone(&shared)).await;
    let mut host = fixture.creator().await;
    let mut web = fixture.client("bob").await;
    let mut phone = fixture.resource("bob", "phone").await;
    let mut idle = fixture.resource("bob", "idle").await;
    let mut failed = fixture.resource("bob", "failed").await;
    join_room(&mut web, "bob").await;
    join_room(&mut phone, "bob").await;
    join_room(&mut failed, "bob").await;
    let host_jid = full_jid(&host);
    let web_jid = full_jid(&web);
    let phone_jid = full_jid(&phone);
    let failed_jid = full_jid(&failed);
    let room = room();
    let call = CallId::try_new(room.as_str()).expect("room call");
    let (binding, admin) = if dedicated {
        bind_dedicated(&fixture, &shared, &descriptor, &host_jid, &call).await
    } else {
        join_call(&mut host, "host-mute-binding").await;
        let binding = fixture
            .manager
            .resolve_existing(&call)
            .await
            .expect("read binding")
            .expect("incumbent call");
        (binding, Arc::clone(&shared_admin))
    };
    assert!(admin.audit_database.set(fixture.database.clone()).is_ok());
    let id = Some(binding.id);
    *admin.inventory.lock().expect("track inventory") = vec![
        publisher(&host_jid, id, vec![mic("TR_moderator")]),
        publisher(
            &web_jid,
            id,
            vec![
                mic("TR_web"),
                track(
                    "TR_audio_share",
                    TrackKind::Audio,
                    TrackSource::ScreenShareAudio,
                    false,
                ),
                track(
                    "TR_sourceless",
                    TrackKind::Audio,
                    TrackSource::Unknown,
                    false,
                ),
                track("TR_video", TrackKind::Video, TrackSource::Camera, false),
                track(
                    "TR_already_muted",
                    TrackKind::Audio,
                    TrackSource::Microphone,
                    true,
                ),
            ],
        ),
        publisher(&phone_jid, id, vec![mic("TR_phone")]),
        publisher(&failed_jid, id, vec![mic("TR_failed")]),
        publisher(
            &full_jid(&idle),
            Some(CallBindingId::from_uuid(uuid::Uuid::new_v4())),
            vec![mic("TR_stale_binding")],
        ),
    ];

    let reply = execute(&mut host, Jid::from(room.clone())).await;
    let Iq::Result {
        payload: Some(payload),
        ..
    } = reply
    else {
        panic!("expected completed command: {reply:?}");
    };
    let command = Command::from_element(&payload).expect("typed command result");
    assert_eq!(command.status, Some(Status::Completed));
    assert!(command.session_id.is_some());
    let mut actual = admin.muted.lock().expect("mute requests").clone();
    actual.sort();
    let mut expected = vec![
        (web_jid.clone(), "TR_web".to_owned()),
        (web_jid, "TR_sourceless".to_owned()),
        (failed_jid, "TR_failed".to_owned()),
        (phone_jid, "TR_phone".to_owned()),
    ];
    expected.sort();
    assert_eq!(
        actual, expected,
        "only unmuted voice tracks: screen-share audio and video are left alone"
    );
    assert_eq!(admin.inventory_reads.load(Ordering::Relaxed), 1);
    assert_eq!(command.notes.len(), 1);
    assert_eq!(command.notes[0].note_type, NoteType::Warn);
    if dedicated {
        assert_eq!(shared_admin.inventory_reads.load(Ordering::Relaxed), 0);
        assert!(shared_admin
            .muted
            .lock()
            .expect("shared requests")
            .is_empty());
    }

    for client in [&mut web, &mut phone] {
        let message = receive_body(client, "alice muted your audio.").await;
        assert_eq!(message.from, Some(Jid::from(room.clone())));
        assert_eq!(message.to, Some(Jid::from(full_jid(client))));
        assert_eq!(message.type_, MessageType::Normal);
        assert!(has_hint(&message, Hint::NoStore));
        assert!(has_hint(&message, Hint::NoCopy));
        let notice = message
            .payloads
            .iter()
            .find(|payload| payload.is("notice", NS_WADDLE_CALL_NOTICE))
            .expect("structured mute notice");
        assert_eq!(notice.attr("code"), Some("muted-by-moderator"));
        let value = notice
            .get_child("value", NS_WADDLE_CALL_NOTICE)
            .expect("moderator name");
        assert_eq!(value.attr("name"), Some("actor"));
        assert_eq!(value.text(), "alice");
    }
    assert_no_notice(&mut idle).await;
    assert_no_notice(&mut failed).await;
    assert_no_notice(&mut host).await;

    assert_eq!(
        audit_records(&fixture.database, &call).await.len(),
        1,
        "a start in the lifecycle projection"
    );
    let records = mute_records(&fixture.database, &call).await;
    assert_eq!(records.len(), 1, "a separate mute intent");
    let (record, actor, sfu, targets) = records
        .iter()
        .find_map(|record| match record.event() {
            CallAuditEvent::HostMuteAll {
                actor,
                sfu,
                targets,
            } => Some((record, actor, sfu, targets)),
            _ => None,
        })
        .expect("owning tenant's mute intent");
    assert_eq!(record.binding_id(), Some(binding.id));
    assert_eq!(*sfu, SfuId::of(&binding));
    assert_eq!(
        actor,
        &AuditActor::Participant(member(
            &host_jid,
            Some(RoomOccupant {
                room: room.clone(),
                occupant_id: generate_occupant_id(
                    &host_jid.to_bare(),
                    &room,
                    &fixture.state.deps.occupant_id_secret
                ),
            })
        ))
    );
    let mut audited: Vec<_> = targets
        .iter()
        .flat_map(|target| {
            let CallParticipant::Member(subject) = &target.subject else {
                panic!("expected member target: {target:?}");
            };
            assert_eq!(
                subject.room_occupant.as_ref().expect("room occupant").room,
                room
            );
            target
                .tracks
                .iter()
                .map(move |track| (subject.account.clone(), track.as_str().to_owned()))
        })
        .collect();
    audited.sort();
    let mut expected_subjects: Vec<_> = expected
        .into_iter()
        .map(|(jid, sid)| (jid.to_bare(), sid))
        .collect();
    expected_subjects.sort();
    assert_eq!(audited, expected_subjects);
}

#[tokio::test]
async fn host_mute_uses_the_shared_binding() {
    exercise_mute_all(false).await;
}

#[tokio::test]
async fn host_mute_stays_with_the_dedicated_incumbent() {
    exercise_mute_all(true).await;
}
async fn mute_records(db: &Database, call: &CallId) -> Vec<AuditRecord> {
    AuditTrailStore::new(db.clone())
        .read_host_mute_all(100)
        .await
        .expect("read host mute audit")
        .into_iter()
        .filter(|record| record.call_id() == call)
        .collect()
}

pub(super) fn completion_note(reply: Iq) -> Note {
    let Iq::Result {
        payload: Some(payload),
        ..
    } = reply
    else {
        panic!("expected completed command: {reply:?}");
    };
    let result = Command::from_element(&payload).expect("typed command result");
    assert_eq!(result.status, Some(Status::Completed));
    assert_eq!(result.notes.len(), 1);
    result.notes.into_iter().next().expect("completion note")
}

pub(super) async fn live_mute_fixture() -> (Fixture, WsXmppClient, Arc<MuteAdmin>, CallBinding) {
    let endpoint =
        WebsocketUrl::try_new(PROVIDER_URL.parse().expect("shared URL")).expect("endpoint");
    let key = ApiKey::new("fixture-shared-mute-key");
    let descriptor = ProviderDescriptor::shared(endpoint.clone(), &key).expect("shared descriptor");
    let (provider, admin) = mock_sfu(&endpoint, key.as_str(), SECRET);
    let fixture = Fixture::with_provider(&manifest(true), descriptor, provider).await;
    let mut host = fixture.creator().await;
    join_call(&mut host, "host-mute-outcomes").await;
    let call = CallId::try_new(room().as_str()).expect("call ID");
    let binding = fixture
        .manager
        .resolve_existing(&call)
        .await
        .expect("resolve call")
        .expect("live call");
    assert!(admin.audit_database.set(fixture.database.clone()).is_ok());
    (fixture, host, admin, binding)
}

#[tokio::test]
async fn a_publication_listing_failure_returns_an_iq_error_without_audit_or_mute() {
    let (fixture, mut host, admin, binding) = live_mute_fixture().await;
    admin.fail_listing.store(true, Ordering::Relaxed);

    assert_error(
        execute(&mut host, Jid::from(room())).await,
        DefinedCondition::ServiceUnavailable,
    );

    assert_eq!(admin.inventory_reads.load(Ordering::Relaxed), 1);
    assert!(admin.muted.lock().expect("mute RPCs").is_empty());
    assert!(mute_records(&fixture.database, &binding.call_id)
        .await
        .is_empty());
}

#[tokio::test]
async fn zero_targets_complete_with_an_informational_note() {
    let (fixture, mut host, admin, binding) = live_mute_fixture().await;
    let reply = execute(&mut host, Jid::from(room())).await;
    assert_eq!(completion_note(reply), Note::info("Muted 0 audio tracks."));
    assert!(admin.muted.lock().expect("mute RPCs").is_empty());
    let records = mute_records(&fixture.database, &binding.call_id).await;
    assert!(
        matches!(records.as_slice(), [record] if matches!(record.event(),
            CallAuditEvent::HostMuteAll { targets, .. } if targets.is_empty()
        ))
    );
}

#[tokio::test]
async fn all_failed_mutes_return_an_iq_error_keep_the_intent_and_send_no_notice() {
    let (fixture, mut host, admin, binding) = live_mute_fixture().await;
    let mut participant = fixture.client("participant").await;
    join_room(&mut participant, "participant").await;
    *admin.inventory.lock().expect("publications") = vec![publisher(
        &full_jid(&participant),
        Some(binding.id),
        vec![mic("TR_failed")],
    )];
    assert_error(
        execute(&mut host, Jid::from(room())).await,
        DefinedCondition::InternalServerError,
    );
    assert_eq!(admin.muted.lock().expect("mute RPCs").len(), 1);
    assert_eq!(
        mute_records(&fixture.database, &binding.call_id)
            .await
            .len(),
        1
    );
    assert_no_notice(&mut participant).await;
}
