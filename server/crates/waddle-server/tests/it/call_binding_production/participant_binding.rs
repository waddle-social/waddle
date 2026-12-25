use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use minidom::Element;
use waddle_server::call_binding::{BindingEndReason, CallBinding, ProviderDescriptor};
use waddle_server::test_support::{
    drain_bound_call_teardown_at, drain_terminal_muji_at_admission, livekit_application_router,
};
use waddle_server::time::now_ms;
use waddle_sfu::{
    ApiKey, CallId, Identity, Jwt, LiveParticipant, ParticipantAttributes, ParticipantSid, RoomSid,
    SfuReconciler, SfuService, WebsocketUrl,
};
use waddle_ws_test_support::iq::send_stanza;
use waddle_ws_test_support::WsXmppClient;
use waddle_xmpp::ns::JABBER_CLIENT;
use waddle_xmpp::xep::xep0166::NS_JINGLE;
use waddle_xmpp::xep::xep0167::MediaKind;
use waddle_xmpp::xep::xep0272::{find_muji, Creator, Muji, MujiContent};
use waddle_xmpp::xep::xep_waddle_livekit_transport::{
    WaddleLiveKitTransport, NS_WADDLE_LIVEKIT_TRANSPORT,
};

use super::host_mute::{mock_sfu, MuteAdmin};
use super::participant_notices::{full_jid, join_call, join_room, room, Fixture};
use super::{deliver_audit_webhook, manifest, PROVIDER_URL, SECRET};

const FIRST_ROOM: &str = "RM_first_call";
const CURRENT_ROOM: &str = "RM_current_call";
const REOPENED_ROOM: &str = "RM_reopened_call";
const REPORTED_SID: &str = "PA_reported";

async fn advertise_call(host: &mut WsXmppClient) {
    let occupant = format!("{}/alice", room());
    for marker in [
        Muji::preparing(),
        Muji::with_contents(vec![MujiContent::new(
            "audio",
            Creator::Initiator,
            MediaKind::Audio,
        )]),
    ] {
        let presence = Element::builder("presence", JABBER_CLIENT)
            .attr(
                minidom::rxml::xml_ncname!("to").to_owned(),
                occupant.as_str(),
            )
            .append(marker.to_element())
            .build();
        send_stanza(host, presence).await;
        host.recv_until(|frame| {
            frame.parse::<Element>().is_ok_and(|element| {
                element.attr("from") == Some(occupant.as_str())
                    && find_muji(&element).and_then(|muji| Muji::try_from(muji).ok())
                        == Some(marker.clone())
            })
        })
        .await
        .expect("Muji presence echo");
    }
}

#[derive(serde::Deserialize)]
struct Credential {
    sub: String,
    attributes: ParticipantAttributes,
}

impl Credential {
    async fn join(client: &mut WsXmppClient, session: &str) -> (Jwt, Self) {
        let frames = join_call(client, session).await;
        let accept = frames
            .last()
            .expect("session-accept")
            .parse::<Element>()
            .expect("IQ");
        let jingle = accept
            .get_child("jingle", NS_JINGLE)
            .expect("Jingle payload");
        let transport = jingle
            .children()
            .find_map(|content| content.get_child("transport", NS_WADDLE_LIVEKIT_TRANSPORT))
            .expect("LiveKit transport");
        let WaddleLiveKitTransport::Issued(transport) =
            WaddleLiveKitTransport::try_from(transport).expect("transport")
        else {
            panic!("expected issued transport");
        };
        let credential = Self::verify(&transport.token);
        assert_eq!(credential.sub, full_jid(client).as_str());
        (transport.token, credential)
    }

    fn verify(token: &Jwt) -> Self {
        jsonwebtoken::decode::<Self>(
            token.as_str(),
            &jsonwebtoken::DecodingKey::from_secret(SECRET.as_bytes()),
            &jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::HS256),
        )
        .expect("verify join token")
        .claims
    }

    fn participant(&self, sid: &str) -> LiveParticipant {
        LiveParticipant {
            identity: Identity::from_jid(self.sub.parse().expect("account identity")),
            participant_sid: Some(ParticipantSid::try_new(sid).expect("participant SID")),
            media_generation: self.attributes.media_generation,
            binding_id: self.attributes.binding_id,
            jti_hash: self.attributes.jti_hash.clone(),
            media_access: None,
        }
    }

    async fn joined(
        &self,
        app: &axum::Router,
        event: &str,
        room_sid: impl Into<Option<&str>>,
        sid: &str,
    ) {
        let room_sid = room_sid.into();
        assert_eq!(
            deliver_audit_webhook(app, serde_json::json!({
                "event": "participant_joined",
                "id": event,
                "createdAt": chrono::Utc::now().timestamp(),
                "room": {"name": room().as_str(), "sid": room_sid},
                "participant": {"identity": self.sub, "sid": sid, "attributes": self.attributes},
            })).await,
            StatusCode::OK
        );
    }
}

struct RoomCalls {
    fixture: Fixture,
    /// Stays connected: a host that leaves ends its place in the call.
    _host: WsXmppClient,
    bob: WsXmppClient,
    app: axum::Router,
    admin: Arc<MuteAdmin>,
    binding: CallBinding,
    first_token: Jwt,
    current: LiveParticipant,
}

impl RoomCalls {
    async fn start() -> Self {
        Self::start_with_room_proof(true).await
    }

    async fn start_with_room_proof(observe_current_room: bool) -> Self {
        let endpoint =
            WebsocketUrl::try_new(PROVIDER_URL.parse().expect("shared URL")).expect("endpoint");
        let key = ApiKey::new("fixture-binding-key");
        let descriptor = ProviderDescriptor::shared(endpoint.clone(), &key).expect("descriptor");
        let (provider, admin) = mock_sfu(&endpoint, key.as_str(), SECRET);
        let fixture = Fixture::with_provider(&manifest(true), descriptor, provider).await;
        let app = livekit_application_router(Arc::clone(&fixture.state));
        let mut host = fixture.creator().await;
        let mut bob = fixture.client("bob").await;
        join_room(&mut bob, "bob").await;
        let call = CallId::try_new(room().as_str()).expect("call");
        let (first_token, first) = Credential::join(&mut bob, "first-call").await;
        *admin.room_sid.lock().expect("room SID") =
            Some(RoomSid::try_new(FIRST_ROOM).expect("room SID"));
        *admin.occupancy.lock().expect("occupancy") = vec![first.participant("PA_first")];
        first
            .joined(&app, "EV_first_join", FIRST_ROOM, "PA_first")
            .await;
        let previous = fixture
            .manager
            .resolve_existing(&call)
            .await
            .expect("lookup")
            .expect("first binding");
        assert_eq!(first.attributes.binding_id, Some(previous.id));
        admin.occupancy.lock().expect("occupancy").clear();
        assert!(fixture
            .manager
            .end_confirmed(&previous, BindingEndReason::Completed)
            .await
            .expect("end first call"));
        drain_terminal_muji_at_admission(&fixture.state, &call)
            .await
            .expect("terminal cleanup");

        advertise_call(&mut host).await;
        let (_, host_credential) = Credential::join(&mut host, "current-call").await;
        let current = host_credential.participant("PA_host");
        *admin.room_sid.lock().expect("room SID") =
            Some(RoomSid::try_new(CURRENT_ROOM).expect("room SID"));
        *admin.occupancy.lock().expect("occupancy") = vec![current.clone()];
        if observe_current_room {
            host_credential
                .joined(&app, "EV_host_join", CURRENT_ROOM, "PA_host")
                .await;
        }
        let binding = fixture
            .manager
            .resolve_existing(&call)
            .await
            .expect("lookup")
            .expect("current binding");
        assert_ne!(binding.id, previous.id);
        assert_eq!(current.binding_id, Some(binding.id));
        assert_eq!(
            binding.observed_room_sid.as_ref().map(RoomSid::as_str),
            observe_current_room.then_some(CURRENT_ROOM)
        );
        Self {
            fixture,
            _host: host,
            bob,
            app,
            admin,
            binding,
            first_token,
            current,
        }
    }

    fn place_participant(&self) -> Identity {
        let participant = Credential::verify(&self.first_token).participant(REPORTED_SID);
        let identity = participant.identity.clone();
        self.admin
            .occupancy
            .lock()
            .expect("occupancy")
            .push(participant);
        identity
    }

    async fn report(&self, event: &str, room_sid: Option<&str>) {
        Credential::verify(&self.first_token)
            .joined(&self.app, event, room_sid, REPORTED_SID)
            .await;
    }

    async fn reconcile(&self) {
        let (_, authority) = self.fixture.manager.authorities().await.remove(0);
        authority
            .reconcile_media_bindings(now_ms())
            .await
            .expect("reconcile provider occupancy");
    }

    async fn queued(&self) -> u64 {
        self.fixture
            .manager
            .binding_outbox(&self.binding.call_id)
            .expect("outbox")
            .queue_stats()
            .await
            .expect("queue stats")
            .queued_count
    }

    async fn drain(&self) {
        let outbox = self
            .fixture
            .manager
            .binding_outbox(&self.binding.call_id)
            .expect("outbox");
        drain_bound_call_teardown_at(&self.fixture.state, &outbox, now_ms())
            .await
            .expect("drain participant removals");
    }

    async fn assert_removal(&self, identity: Identity) {
        self.drain().await;
        assert_eq!(*self.admin.removals.lock().expect("removals"), [identity]);
        assert_eq!(
            self.admin.occupancy.lock().expect("occupancy").as_slice(),
            std::slice::from_ref(&self.current)
        );
    }

    async fn await_grants(&self, identity: &Identity) {
        while !self
            .admin
            .grant_updates
            .lock()
            .expect("grant updates")
            .contains(identity)
        {
            self.admin.grant_updated.notified().await;
        }
    }
}

#[tokio::test]
async fn a_participant_belongs_to_the_call_its_credential_was_issued_for() {
    let calls = RoomCalls::start().await;
    let identity = calls.place_participant();
    calls.report("EV_reported_join", Some(CURRENT_ROOM)).await;
    calls.assert_removal(identity).await;
    assert_eq!(
        calls
            .fixture
            .manager
            .router()
            .participants_for_call(&calls.binding.call_id),
        [calls.current.identity],
    );
}

#[tokio::test]
async fn occupancy_enforces_the_participants_credential_binding() {
    let calls = RoomCalls::start().await;
    let identity = calls.place_participant();
    calls.reconcile().await;
    calls.assert_removal(identity).await;
}

#[tokio::test]
async fn a_participant_with_a_current_credential_and_different_sid_keeps_its_place() {
    let mut calls = RoomCalls::start().await;
    calls.report("EV_exact_report", Some(CURRENT_ROOM)).await;
    assert_eq!(calls.queued().await, 1);
    let (_, credential) = Credential::join(&mut calls.bob, "current-participant").await;
    let current_bob = credential.participant("PA_current_bob");
    calls
        .admin
        .occupancy
        .lock()
        .expect("occupancy")
        .push(current_bob.clone());
    credential
        .joined(&calls.app, "EV_current_bob", CURRENT_ROOM, "PA_current_bob")
        .await;
    calls.drain().await;
    assert!(calls.admin.removals.lock().expect("removals").is_empty());
    assert_eq!(
        *calls.admin.occupancy.lock().expect("occupancy"),
        [calls.current, current_bob]
    );
}

#[tokio::test]
async fn an_observation_requires_the_current_room_sid() {
    let calls = RoomCalls::start().await;
    calls.place_participant();
    calls.report("EV_first_room_join", Some(FIRST_ROOM)).await;
    assert_eq!(calls.queued().await, 0);
    calls.drain().await;
    assert!(calls.admin.removals.lock().expect("removals").is_empty());
}

#[tokio::test]
async fn only_a_current_credential_can_prove_the_room_sid() {
    let calls = RoomCalls::start_with_room_proof(false).await;
    let identity = calls.place_participant();
    calls.report("EV_room_proof_join", Some(CURRENT_ROOM)).await;
    assert_eq!(calls.queued().await, 0);
    let binding = calls
        .fixture
        .manager
        .resolve_existing(&calls.binding.call_id)
        .await
        .expect("lookup")
        .expect("current binding");
    assert!(binding.observed_room_sid.is_none());
    calls.reconcile().await;
    calls.assert_removal(identity).await;
}

#[tokio::test]
async fn account_credential_enforcement_leaves_the_recorder_connected() {
    let calls = RoomCalls::start().await;
    calls.admin.foreign.store(1, Ordering::Relaxed);
    let recorder = Credential {
        sub: "recorder".into(),
        attributes: Credential::verify(&calls.first_token).attributes,
    };
    recorder
        .joined(&calls.app, "EV_recorder_join", CURRENT_ROOM, "PA_recorder")
        .await;
    assert_eq!(calls.queued().await, 0);
    let identity = calls.place_participant();
    calls.reconcile().await;
    calls.assert_removal(identity).await;
}

#[tokio::test]
async fn voice_grants_follow_the_participants_credential_binding() {
    let calls = RoomCalls::start().await;
    let host = &calls.current.identity;
    tokio::time::timeout(Duration::from_secs(3), calls.await_grants(host))
        .await
        .expect("the host's join received a grant");
    calls
        .admin
        .grant_updates
        .lock()
        .expect("grant updates")
        .clear();

    let identity = calls.place_participant();
    calls.report("EV_voice_join", Some(CURRENT_ROOM)).await;
    assert_eq!(
        calls
            .fixture
            .manager
            .router()
            .live_participants(&calls.binding.call_id)
            .await,
        Some(vec![host.clone()]),
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(50), calls.await_grants(&identity))
            .await
            .is_err(),
        "the credential did not belong to the current call"
    );
}

#[tokio::test]
async fn repeated_observations_share_an_open_ejection() {
    let calls = RoomCalls::start().await;
    let identity = calls.place_participant();
    calls.report("EV_one_observation", Some(CURRENT_ROOM)).await;
    calls
        .report("EV_another_observation", Some(CURRENT_ROOM))
        .await;
    assert_eq!(calls.queued().await, 1);
    calls.assert_removal(identity).await;
}

/// The SFU can open the call's room again under another SID. A participant
/// holding the call's own credential proves the new room.
#[tokio::test]
async fn occupancy_enforces_the_credential_binding_in_a_reopened_room() {
    let calls = RoomCalls::start().await;
    *calls.admin.room_sid.lock().expect("room SID") =
        Some(RoomSid::try_new(REOPENED_ROOM).expect("room SID"));
    let identity = calls.place_participant();
    calls.reconcile().await;
    calls.assert_removal(identity).await;
}

#[tokio::test]
async fn occupancy_of_an_unproven_room_removes_nobody() {
    let calls = RoomCalls::start().await;
    *calls.admin.room_sid.lock().expect("room SID") =
        Some(RoomSid::try_new(REOPENED_ROOM).expect("room SID"));
    calls.admin.occupancy.lock().expect("occupancy").clear();
    calls.place_participant();
    calls.reconcile().await;
    assert_eq!(calls.queued().await, 0);
}

#[tokio::test]
async fn a_participant_without_a_credential_binding_keeps_its_place() {
    let calls = RoomCalls::start().await;
    calls.place_participant();
    calls.admin.occupancy.lock().expect("occupancy")[1].binding_id = None;
    calls.reconcile().await;
    assert_eq!(calls.queued().await, 0);
}

/// [`RoomCalls::report`] asserts that LiveKit is not asked to deliver again.
#[tokio::test]
async fn a_report_without_a_room_sid_queues_nothing() {
    let calls = RoomCalls::start().await;
    calls.place_participant();
    calls.report("EV_no_room_sid", None).await;
    assert_eq!(calls.queued().await, 0);
}
