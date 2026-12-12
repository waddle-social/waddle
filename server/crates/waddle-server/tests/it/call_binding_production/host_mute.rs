//! Production routing, audit and device delivery for the room mute command.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use jid::{FullJid, Jid};
use waddle_server::audit_trail::{AuditActor, CallAuditEvent, RoomOccupant, SfuId};
use waddle_server::call_binding::{CallBinding, ProviderDescriptor};
use waddle_server::db::Database;
use waddle_sfu::{
    AdminCallSite, ApiKey, ApiSecret, CallBindingId, CallId, Identity, ListedRoom, LiveKitAdmin,
    LiveKitSfu, ParticipantPublications, RoomOccupancy, SfuConfig, SfuError, TenantSfu, TrackKind,
    TrackMuteOutcome, TrackPublication, TrackSid, TrackSource, TurnHost, TurnSharedSecret,
    WebsocketUrl,
};
use waddle_xmpp::xep::xep0004::FromElement;
use waddle_xmpp::xep::xep0050::{Command, NoteType, Status};
use waddle_xmpp::xep::xep0334::{has_hint, Hint};
use waddle_xmpp::xep::xep0421::generate_occupant_id;
use waddle_xmpp::xep::xep_waddle_call_notice::NS_WADDLE_CALL_NOTICE;
use xmpp_parsers::iq::Iq;
use xmpp_parsers::message::MessageType;

use super::participant_notices::{
    assert_no_notice, full_jid, join_call, join_room, receive_body, room, Fixture,
};
use super::xep0050_call_mute_all_ws::execute;
use super::{audit_records, manifest, member, replacement_manifest, AdminFuture};
use super::{PROVIDER_URL, REPLACEMENT_SECRET, SECRET};

#[derive(Default)]
struct MuteAdmin {
    inventory: Mutex<Vec<ParticipantPublications>>,
    inventory_reads: AtomicUsize,
    muted: Mutex<Vec<(FullJid, String)>>,
    audit_database: OnceLock<Database>,
}

impl LiveKitAdmin for MuteAdmin {
    fn list_rooms(&self, _: AdminCallSite) -> AdminFuture<'_, Vec<ListedRoom>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    accept_admin_mutations!();

    fn room_occupancy<'a>(
        &'a self,
        _: AdminCallSite,
        _: &'a CallId,
    ) -> AdminFuture<'a, RoomOccupancy> {
        Box::pin(async { Ok(RoomOccupancy::default()) })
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
            Ok(self.inventory.lock().expect("track listing").clone())
        })
    }

    fn mute_published_track<'a>(
        &'a self,
        site: AdminCallSite,
        call: &'a CallId,
        identity: &'a Identity,
        track: &'a TrackSid,
        muted: bool,
    ) -> AdminFuture<'a, TrackMuteOutcome> {
        Box::pin(async move {
            assert_eq!(site, AdminCallSite::HostControl);
            assert_eq!(call.as_str(), room().as_str());
            assert!(muted);
            let db = self.audit_database.get().expect("audit database");
            let records = audit_records(db, call).await;
            assert!(
                records.iter().any(|record| matches!(
                    record.event(),
                    CallAuditEvent::HostMuteAll { targets, .. } if targets.iter().any(|target| {
                        &target.identity == identity.as_jid() && target.tracks.contains(track)
                    })
                )),
                "exact mute intent must commit before the provider request"
            );
            self.muted
                .lock()
                .expect("muted tracks")
                .push((identity.as_jid().clone(), track.as_str().to_owned()));
            match track.as_str() {
                "TR_vanished" => Ok(TrackMuteOutcome::Missing),
                "TR_failed" => Err(SfuError::AdminCallFailed {
                    status: 500,
                    body: String::new(),
                }),
                _ => Ok(TrackMuteOutcome::Applied),
            }
        })
    }
}

fn mock_sfu(
    endpoint: &WebsocketUrl,
    api_key: &str,
    secret: &str,
) -> (Arc<TenantSfu>, Arc<MuteAdmin>) {
    let admin = Arc::new(MuteAdmin::default());
    let config = SfuConfig {
        api_key: ApiKey::new(api_key),
        api_secret: ApiSecret::from_text(secret).expect("fixture secret"),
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

fn publisher(
    jid: &FullJid,
    binding: Option<CallBindingId>,
    tracks: Vec<TrackPublication>,
) -> ParticipantPublications {
    ParticipantPublications {
        identity: Identity::from_jid(jid.clone()),
        participant_sid: None,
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

fn mic(sid: &str) -> TrackPublication {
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
            &[Identity::from_jid(host.clone())],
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
    join_room(&mut web, "bob").await;
    join_room(&mut phone, "bob").await;
    let host_jid = full_jid(&host);
    let web_jid = full_jid(&web);
    let phone_jid = full_jid(&phone);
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
                track("TR_video", TrackKind::Video, TrackSource::Camera, false),
                track(
                    "TR_already_muted",
                    TrackKind::Audio,
                    TrackSource::Microphone,
                    true,
                ),
                mic("TR_vanished"),
                mic("TR_failed"),
            ],
        ),
        publisher(&phone_jid, id, vec![mic("TR_phone")]),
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
        (web_jid.clone(), "TR_audio_share".to_owned()),
        (web_jid.clone(), "TR_vanished".to_owned()),
        (web_jid, "TR_failed".to_owned()),
        (phone_jid, "TR_phone".to_owned()),
    ];
    expected.sort();
    assert_eq!(actual, expected, "only matching unmuted audio tracks");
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
    assert_no_notice(&mut host).await;

    let records = audit_records(&fixture.database, &call).await;
    assert_eq!(records.len(), 2, "one start and one mute intent");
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
            target
                .tracks
                .iter()
                .map(|track| (target.identity.clone(), track.as_str().to_owned()))
        })
        .collect();
    audited.sort();
    assert_eq!(audited, expected);
}

#[tokio::test]
async fn host_mute_uses_the_shared_binding() {
    exercise_mute_all(false).await;
}

#[tokio::test]
async fn host_mute_stays_with_the_dedicated_incumbent() {
    exercise_mute_all(true).await;
}
