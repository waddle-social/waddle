//! #3349: an account of another tenant of the same server in a room's call.
//!
//! `example.com` owns the room and the call; `bob@other.example` is the
//! visitor, whose own tenant has calls switched off in every test here: the
//! room's owner alone decides about its calls (ADR-0023). Everything crosses
//! the real WebSocket of one server; only LiveKit is a fake.

use std::future::Future;
use std::sync::{mpsc, Arc};
use std::time::Duration;

use jid::{BareJid, FullJid};
use minidom::Element;
use waddle_server::audit_trail::{CallAuditEvent, CallParticipant};
use waddle_server::call_binding::{BindingEndReason, CallBinding};
use waddle_server::config::MultiTenantConfig;
use waddle_server::db::{Database, DatabaseError};
use waddle_server::server::tenancy_bootstrap::TenantManifestSpec;
use waddle_server::test_support::{
    account_resources, attach_co_hosted_room_hosts, call_fixture_room_registry,
    livekit_application_router, make_server_owner, publish_authorized_call_participant_with,
    reload_tenants, remove_tenant, run_session_expiry_sweep,
    websocket_state_with_durable_calls_across_tenants,
};
use waddle_sfu::{CallId, Identity, ParticipantAttributes, SfuService, VideoGrant};
use waddle_ws_test_support::iq::{round_trip, unlock_created_room};
use waddle_ws_test_support::WsXmppClient;
use waddle_xmpp::disco::{DISCO_INFO_NS, DISCO_ITEMS_NS};
use waddle_xmpp::muc::admin::{build_admin_items_query, AdminItem};
use waddle_xmpp::muc::presence::NS_MUC;
use waddle_xmpp::muc::room_actor::GetSnapshot;
use waddle_xmpp::muc::room_registry_actor::GetRoom;
use waddle_xmpp::ns::JABBER_CLIENT;
use waddle_xmpp::xep::xep0166::NS_JINGLE;
use waddle_xmpp::xep::xep0167::MediaKind;
use waddle_xmpp::xep::xep0272::{find_muji, Creator, Muji, MujiContent, NS_MUJI};
use waddle_xmpp::xep::xep_waddle_call_thread::NS_WADDLE_CALL_THREAD;
use waddle_xmpp::xep::xep_waddle_in_call::NS_WADDLE_IN_CALL;
use waddle_xmpp::xep::xep_waddle_livekit_transport::{
    WaddleLiveKitTransport, NS_WADDLE_LIVEKIT_TRANSPORT,
};
use waddle_xmpp::{Affiliation, Role};
use waddle_xmpp_core::OccupancySessionGeneration;
use xmpp_parsers::iq::Iq;
use xmpp_parsers::jingle::Action;
use xmpp_parsers::stanza_error::DefinedCondition;

use crate::co_hosted_tenant_federation::{features, Client, ARRIVES, QUIET};

use super::host_mute::races::set_role;
use super::participant_notices::{
    full_jid, join_call, join_call_response, join_room, set_room_level, Fixture,
};
use super::viewer_admission::moderate;
use super::{audit_records, deliver_audit_webhook, jingle_iq, provider, CountingAdmin, SECRET};

macro_rules! attr {
    ($name:literal) => {
        minidom::rxml::xml_ncname!($name).to_owned()
    };
}

pub(super) const OWNER: &str = "example.com";
const MIXER: &str = "calls.example.com";
pub(super) const HOME: &str = "other.example";
/// The room the shared fixture creates.
pub(super) const ROOM: &str = "notices@muc.example.com";

fn call() -> CallId {
    CallId::try_new(ROOM).expect("room call")
}

/// The owning tenant with its calls and its visitors switched as given.
pub(super) fn owner(calls: bool, visitors: bool) -> TenantManifestSpec {
    serde_json::from_value(serde_json::json!({
        "tenantId": OWNER, "admins": [], "hostnames": [OWNER],
        "calls": {"enabled": calls, "visitorsEnabled": visitors}
    }))
    .expect("owner manifest")
}

pub(super) fn home() -> TenantManifestSpec {
    serde_json::from_value(serde_json::json!({
        "tenantId": HOME, "admins": [], "hostnames": [HOME], "calls": {"enabled": false}
    }))
    .expect("visitor's home manifest")
}

/// Another tenant that offers calls to visitors, with a room of its own.
pub(super) const THIRD: &str = "third.example";
const THIRD_MIXER: &str = "calls.third.example";
pub(super) const DEN: &str = "den@muc.third.example";

pub(super) fn third() -> TenantManifestSpec {
    serde_json::from_value(serde_json::json!({
        "tenantId": THIRD, "admins": [], "hostnames": [THIRD], "calls": {"enabled": true}
    }))
    .expect("third tenant's manifest")
}

/// One server with the room's owner, the visitor's home and a third tenant.
pub(super) struct Visit {
    pub(super) fixture: Fixture,
    pub(super) home_database: Database,
    livekit: Arc<CountingAdmin>,
}

impl Visit {
    pub(super) async fn start(owner: &TenantManifestSpec) -> Self {
        Self::with_home(owner, home(), MultiTenantConfig::default()).await
    }

    pub(super) async fn with_home(
        owner: &TenantManifestSpec,
        home: TenantManifestSpec,
        deployment: MultiTenantConfig,
    ) -> Self {
        let (descriptor, provider, livekit) = provider();
        let owner_database = Database::in_memory("visited-owner")
            .await
            .expect("owner database");
        let home_database = Database::in_memory("visitor-home")
            .await
            .expect("home database");
        let third_database = Database::in_memory("visited-third")
            .await
            .expect("third database");
        let (state, owner_database, manager) = websocket_state_with_durable_calls_across_tenants(
            descriptor,
            provider,
            owner,
            deployment,
            owner_database,
            Duration::from_secs(60),
            &[(home, home_database.clone()), (third(), third_database)],
        )
        .await;
        attach_co_hosted_room_hosts(&state);
        Self {
            fixture: Fixture::serve(state, owner_database, manager).await,
            home_database,
            livekit,
        }
    }

    /// The operator publishes other settings for the owning tenant.
    pub(super) fn reload(&self, owner: &TenantManifestSpec) {
        reload_tenants(&self.fixture.state, &[owner.clone(), home(), third()]);
    }

    pub(super) async fn visitor(&self, localpart: &str) -> Client {
        Client(self.fixture.client_at(HOME, localpart).await)
    }

    pub(super) fn on_next_occupancy_probe(&self, happens: impl FnOnce() + Send + 'static) {
        self.livekit.on_next_occupancy_probe(happens);
    }

    pub(super) fn provider_counts(&self) -> [usize; 3] {
        self.livekit.counts()
    }

    pub(super) fn set_reported_room(
        &self,
        call: &CallId,
        sid: &str,
        participants: Vec<waddle_sfu::LiveParticipant>,
    ) {
        self.livekit.list(vec![waddle_sfu::ListedRoom {
            name: waddle_sfu::ListedRoomName::Waddle(call.clone()),
            sid: Some(waddle_sfu::RoomSid::try_new(sid).expect("room SID")),
            num_participants: Some(participants.len() as u64),
        }]);
        self.livekit.set_live(call, participants);
    }

    pub(super) fn clear_reported_rooms(&self) {
        self.livekit.list(Vec::new());
    }

    pub(super) fn removed_from_sfu(&self) -> Vec<Identity> {
        self.livekit.removed.lock().expect("removals").clone()
    }

    pub(super) fn in_call(&self, participant: &FullJid) -> bool {
        self.in_call_of(&call(), participant)
    }

    fn in_call_of(&self, call: &CallId, participant: &FullJid) -> bool {
        self.fixture
            .manager
            .router()
            .has_call_participant(call, &Identity::from_jid(participant.clone()))
    }

    /// The occupancy the room holds for `occupant`.
    async fn seat(&self, occupant: &FullJid) -> OccupancySessionGeneration {
        let room = ROOM.parse().expect("room");
        let actor = call_fixture_room_registry(&self.fixture.state, &room)
            .ask(GetRoom { room_jid: room })
            .await
            .expect("room lookup")
            .expect("a live room");
        let snapshot = actor.ask(GetSnapshot).await.expect("room snapshot");
        snapshot
            .room
            .session_generation(occupant)
            .expect("a seated occupant")
    }

    pub(super) async fn binding(&self) -> CallBinding {
        self.fixture
            .manager
            .resolve_existing(&call())
            .await
            .expect("read the binding")
            .expect("a running call")
    }
}

/// The addresses an XEP-0030 item list names.
async fn listed(client: &mut Client, to: &str, id: &str) -> Vec<String> {
    let query = Element::builder("query", DISCO_ITEMS_NS).build();
    let items = client.iq("get", to, id, query).await;
    assert_eq!(items.attr("type"), Some("result"), "{items:?}");
    assert_eq!(items.attr("from"), Some(to));
    items
        .get_child("query", DISCO_ITEMS_NS)
        .expect("an item list")
        .children()
        .filter_map(|item| item.attr("jid").map(str::to_owned))
        .collect()
}

async fn described(client: &mut Client, to: &str, id: &str) -> Element {
    let query = Element::builder("query", DISCO_INFO_NS).build();
    client.iq("get", to, id, query).await
}

/// The defined condition of a stanza error (RFC 6120 §8.3.3).
pub(super) fn condition(stanza: &Element) -> Option<&str> {
    stanza
        .children()
        .find(|child| child.name() == "error")?
        .children()
        .find(|child| child.ns() == "urn:ietf:params:xml:ns:xmpp-stanzas" && child.name() != "text")
        .map(Element::name)
}

#[tokio::test]
async fn a_visitor_finds_the_mixer_of_a_tenant_that_takes_visitors_into_its_calls() {
    let visit = Visit::start(&owner(true, true)).await;
    let mut bob = visit.visitor("bob").await;

    assert!(listed(&mut bob, OWNER, "services")
        .await
        .contains(&MIXER.to_owned()));
    let info = described(&mut bob, MIXER, "mixer").await;
    assert_eq!(info.attr("type"), Some("result"), "{info:?}");
    let query = info.get_child("query", DISCO_INFO_NS).expect("description");
    assert!(query.children().any(|child| child.name() == "identity"
        && child.attr("category") == Some("conference")
        && child.attr("type") == Some("audio-video")));
    assert!(query
        .children()
        .any(|child| child.name() == "feature"
            && child.attr("var") == Some("urn:xmpp:jingle:muji:0")));
    assert!(listed(&mut bob, MIXER, "mixer-items").await.is_empty());

    for (settings, id) in [(owner(true, false), "closed"), (owner(false, true), "off")] {
        visit.reload(&settings);
        assert!(!listed(&mut bob, OWNER, id)
            .await
            .contains(&MIXER.to_owned()));
        let refused = described(&mut bob, MIXER, &format!("{id}-mixer")).await;
        assert_eq!(condition(&refused), Some("service-unavailable"));
    }
}

/// What the one join token among `frames` lets its holder do.
#[derive(Debug, serde::Deserialize)]
pub(super) struct Token {
    sub: String,
    nbf: i64,
    exp: i64,
    video: VideoGrant,
    pub(super) attributes: ParticipantAttributes,
}

impl Token {
    pub(super) fn subscribe_only(&self) -> bool {
        self.video.can_subscribe && !self.video.can_publish
    }

    pub(super) fn attributes(&self) -> &ParticipantAttributes {
        &self.attributes
    }

    pub(super) fn binding_id(&self) -> waddle_sfu::CallBindingId {
        self.attributes.binding_id.expect("call binding")
    }
}

/// The join token the mixer of the call's owner answered with, signed for
/// that tenant's SFU; `None` when the call was refused.
pub(super) fn token(frames: &[String]) -> Option<Token> {
    let accept = frames
        .iter()
        .filter_map(|frame| frame.parse::<Element>().ok())
        .find(|stanza| {
            stanza.get_child("jingle", NS_JINGLE).is_some_and(|jingle| {
                jingle.attr("action") == Some("session-accept")
                    && stanza.attr("from") == Some(MIXER)
            })
        })?;
    let transport = accept
        .get_child("jingle", NS_JINGLE)?
        .children()
        .find_map(|content| content.get_child("transport", NS_WADDLE_LIVEKIT_TRANSPORT))?;
    let Ok(WaddleLiveKitTransport::Issued(issued)) = WaddleLiveKitTransport::try_from(transport)
    else {
        return None;
    };
    let claims = jsonwebtoken::decode::<Token>(
        issued.token.as_str(),
        &jsonwebtoken::DecodingKey::from_secret(SECRET.as_bytes()),
        &jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::HS256),
    );
    Some(claims.expect("a token signed for the owner's SFU").claims)
}

#[tokio::test]
async fn a_seated_visitor_joins_the_owners_call() {
    let mut settings = owner(true, true);
    let calls = settings.calls.as_mut().expect("calls");
    calls.token_ttl_seconds = Some(45);
    // A tenant that says nothing about visitors lets them in.
    calls.visitors_enabled = None;
    let visit = Visit::start(&settings).await;
    let mut alice = visit.fixture.creator_with_waiting_room_off().await;
    let alice_token = token(&join_call(&mut alice, "host").await).expect("host token");
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;

    let bob_token = token(&join_call_response(&mut bob.0, "visit").await).expect("visitor token");

    assert_eq!(bob_token.sub, "bob@other.example/web");
    assert_eq!(bob_token.video.room, ROOM);
    assert!(bob_token.video.room_join && bob_token.video.can_publish);
    // The owner's 45 seconds, not the deployment's 60; a token is valid from
    // 30 seconds before its issue.
    assert_eq!(bob_token.exp - bob_token.nbf, 45 + 30);
    assert_eq!(
        bob_token.attributes.binding_id, alice_token.attributes.binding_id,
        "both are in the owner's one call"
    );
}

#[tokio::test]
async fn a_visitor_without_voice_joins_the_call_to_listen() {
    let visit = Visit::start(&owner(true, true)).await;
    let mut alice = visit.fixture.creator_with_waiting_room_off().await;
    moderate(&mut alice).await;
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;

    let token = token(&join_call_response(&mut bob.0, "listen").await).expect("visitor token");

    assert!(token.video.can_subscribe && !token.video.can_publish);
}

/// Send a Jingle request and return the answer to it.
async fn jingle(
    client: &mut Client,
    to: &str,
    sid: &str,
    action: Action,
    room: Option<&str>,
) -> Iq {
    let request = jingle_iq(
        &full_jid(&client.0),
        to.parse().expect("address"),
        sid,
        action,
        room,
    );
    round_trip(&mut client.0, request).await
}

/// The condition and text of a refusal.
pub(super) fn refusal(answer: Iq) -> (DefinedCondition, String) {
    let Iq::Error { error, .. } = answer else {
        panic!("expected a refusal: {answer:?}");
    };
    let text = error.texts.into_values().next().unwrap_or_default();
    (error.defined_condition, text)
}

#[tokio::test]
async fn a_visitor_is_refused_a_call_it_has_no_seat_in() {
    let visit = Visit::start(&owner(true, true)).await;
    let mut alice = visit.fixture.creator().await;
    join_call(&mut alice, "host").await;
    let mut bob = visit.visitor("bob").await;

    let unseated = jingle(&mut bob, MIXER, "a", Action::SessionInitiate, Some(ROOM)).await;
    let absent = Some("nowhere@muc.example.com");
    let absent = jingle(&mut bob, MIXER, "b", Action::SessionInitiate, absent).await;

    let unseated = refusal(unseated);
    assert_eq!(unseated.0, DefinedCondition::Forbidden);
    // An outsider cannot tell a room with a call from one that is not there.
    assert_eq!(unseated, refusal(absent));
}

#[tokio::test]
async fn the_mixer_takes_room_calls_of_its_own_tenant_only() {
    let visit = Visit::start(&owner(true, true)).await;
    let mut alice = visit.fixture.creator().await;
    join_call(&mut alice, "host").await;
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;
    let own_room = "den@muc.other.example";
    bob.join(own_room, "bob").await;

    use DefinedCondition::{BadRequest, ServiceUnavailable};
    for (to, sid, room, expected) in [
        // A room of another tenant than the mixer's.
        (MIXER, "foreign", Some(own_room), BadRequest),
        // No room: that is how a 1:1 call is asked for.
        (MIXER, "direct", None, BadRequest),
        // A resource of the mixer is a peer, not the mixer.
        ("calls.example.com/peer", "peer", None, ServiceUnavailable),
        (
            "calls.example.com/peer",
            "room",
            Some(ROOM),
            ServiceUnavailable,
        ),
        (
            "calls@calls.example.com",
            "node",
            Some(ROOM),
            ServiceUnavailable,
        ),
    ] {
        let answer = jingle(&mut bob, to, sid, Action::SessionInitiate, room).await;
        assert_eq!(refusal(answer).0, expected, "{to} {room:?}");
    }
    let ping = Element::builder("ping", "urn:xmpp:ping").build();
    let refused = bob.iq("get", MIXER, "ping", ping).await;
    assert_eq!(condition(&refused), Some("service-unavailable"));
    assert!(visit.in_call(&full_jid(&alice)));
    assert!(!visit.in_call(&full_jid(&bob.0)));
}

/// The server writes the sender's address, so a forged one changes nothing:
/// the call is the visitor's own.
#[tokio::test]
async fn a_visitor_calls_as_itself_whatever_sender_it_writes() {
    let visit = Visit::start(&owner(true, true)).await;
    let alice = full_jid(&visit.fixture.creator_with_waiting_room_off().await);
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;

    let mut request: Element = jingle_iq(
        &full_jid(&bob.0),
        MIXER.parse().expect("mixer"),
        "spoof",
        Action::SessionInitiate,
        Some(ROOM),
    )
    .into();
    request.set_attr(
        minidom::rxml::Namespace::NONE,
        attr!("from"),
        alice.to_string(),
    );
    bob.send(request).await;

    let mut answers = Vec::new();
    while token(&answers).is_none() {
        let answer = bob
            .receives(ARRIVES, |stanza| {
                stanza.name() == "iq" && stanza.attr("from") == Some(MIXER)
            })
            .await
            .expect("the answers to the request");
        assert_ne!(answer.attr("type"), Some("error"), "{answer:?}");
        assert_eq!(answer.attr("to"), Some("bob@other.example/web"));
        answers.push(String::from(&answer));
    }
    let token = token(&answers).expect("visitor token");
    assert_eq!(token.sub, "bob@other.example/web");
    assert!(visit.in_call(&full_jid(&bob.0)));
    assert!(!visit.in_call(&alice));
}

/// The nickname the room seats `bob@other.example` under (XEP-0045 §7.2.9).
const BOB: &str = "notices@muc.example.com/bob@other.example";

pub(super) fn contents(kinds: &[MediaKind]) -> Muji {
    Muji::with_contents(
        kinds
            .iter()
            .map(|kind| MujiContent::new(kind.as_str(), Creator::Initiator, *kind))
            .collect(),
    )
}

/// Send Bob's in-room presence, as our clients do: with the `muc` element.
pub(super) async fn publish(bob: &mut Client, marker: Option<Element>) {
    let presence = Element::builder("presence", JABBER_CLIENT)
        .attr(attr!("to"), BOB)
        .append(Element::builder("x", NS_MUC).build());
    let presence = match marker {
        Some(marker) => presence.append(marker),
        None => Element::builder("presence", JABBER_CLIENT).attr(attr!("to"), BOB),
    };
    bob.send(presence.build()).await;
}

/// The next presence of Bob's occupant `client` receives.
pub(super) async fn bobs_presence(client: &mut Client) -> Element {
    client
        .receives(ARRIVES, |stanza| {
            stanza.name() == "presence" && stanza.attr("from") == Some(BOB)
        })
        .await
        .expect("Bob's presence")
}

pub(super) fn marker(presence: &Element) -> Option<Muji> {
    find_muji(presence).map(|muji| Muji::try_from(muji).expect("a valid marker"))
}

#[tokio::test]
async fn a_visitors_call_marker_reaches_the_room_rebuilt() {
    let visit = Visit::start(&owner(true, true)).await;
    let mut alice = Client(visit.fixture.creator_with_waiting_room_off().await);
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;
    bobs_presence(&mut alice).await;

    // XEP-0272 §Joining: the client waits for its own preparing presence.
    publish(&mut bob, Some(Muji::preparing().to_element())).await;
    assert_eq!(
        marker(&bobs_presence(&mut bob).await),
        Some(Muji::preparing())
    );
    assert_eq!(
        marker(&bobs_presence(&mut alice).await),
        Some(Muji::preparing())
    );

    enters_media(&visit, &mut bob).await;

    let sent: Element = "<muji xmlns='urn:xmpp:jingle:muji:0' room='den@muc.other.example'>\
           <content creator='initiator' name='audio'>\
             <description xmlns='urn:xmpp:jingle:apps:rtp:1' media='audio' ssrc='1'>\
               <payload-type id='111' name='opus'/>\
             </description>\
             <transport xmlns='urn:example:anything'/>\
           </content>\
         </muji>"
        .parse()
        .expect("marker");
    publish(&mut bob, Some(sent)).await;
    let rebuilt = contents(&[MediaKind::Audio]);
    assert_eq!(
        marker(&bobs_presence(&mut bob).await),
        Some(rebuilt.clone())
    );
    assert_eq!(marker(&bobs_presence(&mut alice).await), Some(rebuilt));
}

/// Bob joins the call under the session `visit` and LiveKit reports him in it.
async fn enters_media(visit: &Visit, bob: &mut Client) {
    let token = token(&join_call(&mut bob.0, "visit").await).expect("visitor token");
    let app = livekit_application_router(Arc::clone(&visit.fixture.state));
    report(
        &app,
        "participant_joined",
        &full_jid(&bob.0),
        &token.attributes,
    )
    .await;
}

/// The room's "started a call" message, if `client` gets one in time.
async fn call_started(client: &mut Client, within: Duration) -> Option<Element> {
    client
        .receives(within, |stanza| {
            stanza.name() == "message" && stanza.has_child("call-thread", NS_WADDLE_CALL_THREAD)
        })
        .await
}

#[tokio::test]
async fn a_call_marker_reaches_the_room_once_livekit_has_its_occupant() {
    let visit = Visit::start(&owner(true, true)).await;
    let app = livekit_application_router(Arc::clone(&visit.fixture.state));
    let mut alice = Client(visit.fixture.creator_with_waiting_room_off().await);
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;
    bobs_presence(&mut alice).await;
    let audio = contents(&[MediaKind::Audio]);

    publish(&mut bob, Some(audio.to_element())).await;
    assert_eq!(marker(&bobs_presence(&mut bob).await), Some(audio.clone()));
    assert_eq!(marker(&bobs_presence(&mut alice).await), None);

    // The service accepting him is not the SFU having him.
    let token = token(&join_call(&mut bob.0, "visit").await).expect("visitor token");
    assert_eq!(call_started(&mut alice, QUIET).await, None);

    report(
        &app,
        "participant_joined",
        &full_jid(&bob.0),
        &token.attributes,
    )
    .await;
    assert_eq!(marker(&bobs_presence(&mut alice).await), Some(audio));
    assert!(call_started(&mut alice, ARRIVES).await.is_some());
}

/// Bob's in-room presence with a call marker and in-call markers. As in
/// [`publish`], only one with a call marker has the `muc` element.
async fn publish_in_call(bob: &mut Client, muji: Option<Muji>, in_call: Element) {
    let muc = muji
        .is_some()
        .then(|| Element::builder("x", NS_MUC).build());
    bob.send(
        Element::builder("presence", JABBER_CLIENT)
            .attr(attr!("to"), BOB)
            .append_all(muc)
            .append_all(muji.map(|muji| muji.to_element()))
            .append(in_call)
            .build(),
    )
    .await;
}

fn in_call_markers(presence: &Element) -> Option<Element> {
    presence.get_child("in-call", NS_WADDLE_IN_CALL).cloned()
}

#[tokio::test]
async fn a_visitors_in_call_markers_reach_the_room_while_it_is_in_the_call() {
    let visit = Visit::start(&owner(true, true)).await;
    let mut alice = Client(visit.fixture.creator_with_waiting_room_off().await);
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;
    bobs_presence(&mut alice).await;
    let audio = contents(&[MediaKind::Audio]);
    let raised = |sid: Option<&str>| {
        ["hand-raised", "muted", "other"]
            .into_iter()
            .fold(
                Element::builder("in-call", NS_WADDLE_IN_CALL).attr(attr!("sid"), sid),
                |in_call, state| in_call.append(Element::builder(state, NS_WADDLE_IN_CALL)),
            )
            .build()
    };
    let rebuilt: Element = "<in-call xmlns='urn:waddle:in-call:0'><hand-raised/><muted/></in-call>"
        .parse()
        .expect("in-call markers");

    // Until LiveKit has him, neither his call nor his hand is told.
    publish_in_call(&mut bob, Some(audio.clone()), raised(None)).await;
    let own = bobs_presence(&mut bob).await;
    assert_eq!(in_call_markers(&own), Some(rebuilt.clone()));
    let seen = bobs_presence(&mut alice).await;
    assert_eq!((marker(&seen), in_call_markers(&seen)), (None, None));

    enters_media(&visit, &mut bob).await;
    let seen = bobs_presence(&mut alice).await;
    assert_eq!(marker(&seen), Some(audio.clone()));
    assert_eq!(in_call_markers(&seen), Some(rebuilt.clone()));

    // A later change is told at once, without anything the room cannot read.
    publish_in_call(
        &mut bob,
        Some(audio),
        Element::builder("in-call", NS_WADDLE_IN_CALL).build(),
    )
    .await;
    assert_eq!(in_call_markers(&bobs_presence(&mut alice).await), None);

    // Out of the call there is no hand to raise.
    publish_in_call(&mut bob, None, raised(Some("visit"))).await;
    let seen = bobs_presence(&mut alice).await;
    assert_eq!((marker(&seen), in_call_markers(&seen)), (None, None));
}

#[tokio::test]
async fn a_caller_that_leaves_before_livekit_has_it_started_no_call() {
    let visit = Visit::start(&owner(true, true)).await;
    let mut alice = Client(visit.fixture.creator_with_waiting_room_off().await);
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;
    bobs_presence(&mut alice).await;
    publish(&mut bob, Some(contents(&[MediaKind::Audio]).to_element())).await;
    assert_eq!(marker(&bobs_presence(&mut alice).await), None);
    let token = token(&join_call(&mut bob.0, "visit").await).expect("visitor token");

    publish(&mut bob, None).await;
    assert_eq!(marker(&bobs_presence(&mut alice).await), None);

    // LiveKit's late report finds nothing to tell.
    let app = livekit_application_router(Arc::clone(&visit.fixture.state));
    let jid = full_jid(&bob.0);
    report(&app, "participant_joined", &jid, &token.attributes).await;
    let told = alice
        .receives(QUIET, |stanza| {
            stanza.name() == "message" || find_muji(stanza).is_some()
        })
        .await;
    assert!(told.is_none(), "{told:?}");
}

const NODE_TRAFFIC: &str = "http://jabber.org/protocol/muc#traffic";

/// The answer to a query for the extensions a room allows (XEP-0045
/// §18.1.1).
async fn traffic(client: &mut Client) -> Element {
    let query = Element::builder("query", DISCO_INFO_NS)
        .attr(attr!("node"), NODE_TRAFFIC)
        .build();
    client.iq("get", ROOM, "traffic", query).await
}

/// One payload a visitor may send of every namespace the room lets through,
/// for a presence and for a message with the text "hi @alice". The latter
/// speak of the message the visitor sent with the id `own`, to which the
/// room gave the id `in_room`; its retraction is last.
fn allowed_payloads(in_room: &str) -> (Vec<Element>, Vec<Element>) {
    let of_own = |name: &str, ns: &str| Element::builder(name, ns).attr(attr!("id"), in_room);
    let ns_reactions = "urn:xmpp:reactions:0";
    let reactions = of_own("reactions", ns_reactions)
        .append(Element::builder("reaction", ns_reactions).append("👋"))
        .build();
    let reply = of_own("reply", "urn:xmpp:reply:0").build();
    let retract = of_own("retract", "urn:xmpp:message-retract:1").build();
    let parse = |payloads: &[&str]| {
        payloads
            .iter()
            .map(|payload| payload.parse().expect("payload"))
            .collect()
    };
    (
        parse(&[
            "<c xmlns='http://jabber.org/protocol/caps' hash='sha-1' node='https://c.example' \
               ver='QgayPKawpkPSDYmwT/WM94uAlu0='/>",
            "<muji xmlns='urn:xmpp:jingle:muji:0'><content creator='initiator' name='audio'>\
               <description xmlns='urn:xmpp:jingle:apps:rtp:1' media='audio'/></content></muji>",
            "<in-call xmlns='urn:waddle:in-call:0'><muted/></in-call>",
        ]),
        parse(&[
            "<origin-id xmlns='urn:xmpp:sid:0' id='origin'/>",
            "<replace xmlns='urn:xmpp:message-correct:0' id='own'/>",
            "<fallback xmlns='urn:xmpp:fallback:0' for='urn:xmpp:reply:0'/>",
            "<markable xmlns='urn:xmpp:chat-markers:0'/>",
            "<active xmlns='http://jabber.org/protocol/chatstates'/>",
            "<file-sharing xmlns='urn:xmpp:sfs:0'>\
               <file xmlns='urn:xmpp:file:metadata:0'><name>a.png</name></file>\
               <sources><url-data xmlns='http://jabber.org/protocol/url-data' \
                 target='https://files.example/a.png'/></sources></file-sharing>",
            "<reference xmlns='urn:xmpp:reference:0' type='mention' begin='3' end='9' \
               uri='xmpp:alice@example.com'/>",
        ])
        .into_iter()
        .chain([reactions, reply, retract])
        .collect(),
    )
}

/// The room tells a visitor which extensions it lets through, and lets
/// through exactly those.
#[tokio::test]
async fn the_room_lists_the_extensions_it_lets_a_visitor_send() {
    let visit = Visit::start(&owner(true, true)).await;
    let mut alice = Client(visit.fixture.creator_with_waiting_room_off().await);
    let mut bob = bob_in_call(&visit).await;
    while marker(&bobs_presence(&mut alice).await).is_none() {}

    let answer = traffic(&mut bob).await;
    assert_eq!(answer.attr("type"), Some("result"), "{answer:?}");
    let query = answer.get_child("query", DISCO_INFO_NS).expect("query");
    assert_eq!(query.attr("node"), Some(NODE_TRAFFIC));
    let mut listed = features(&answer);
    listed.sort();

    let unlisted = Element::builder("hats", "urn:waddle:hats:0").build();
    let message = |id: &str, payload: Option<&Element>| {
        Element::builder("message", JABBER_CLIENT)
            .attr(attr!("to"), ROOM)
            .attr(attr!("type"), "groupchat")
            .attr(attr!("id"), id)
            .append(
                Element::builder("body", JABBER_CLIENT)
                    .append("hi @alice")
                    .build(),
            )
            .append_all(payload.cloned())
            .append(unlisted.clone())
            .build()
    };
    bob.send(message("own", None)).await;
    let own = alice
        .receives(ARRIVES, |stanza| stanza.attr("id") == Some("own"))
        .await
        .expect("Bob's message");
    let in_room = own
        .get_child("stanza-id", "urn:xmpp:sid:0")
        .and_then(|id| id.attr("id"))
        .expect("the room's id");
    let (in_presence, in_messages) = allowed_payloads(in_room);
    let mut passed = Vec::new();
    bob.send(
        Element::builder("presence", JABBER_CLIENT)
            .attr(attr!("to"), BOB)
            .append_all(in_presence.iter().cloned())
            .append(unlisted.clone())
            .build(),
    )
    .await;
    let seen = bobs_presence(&mut alice).await;
    assert!(!seen.children().any(|child| child.ns() == unlisted.ns()));
    passed.extend(
        in_presence
            .iter()
            .map(Element::ns)
            .filter(|ns| seen.children().any(|child| child.ns() == *ns)),
    );
    for payload in &in_messages {
        bob.send(message(payload.name(), Some(payload))).await;
    }
    for payload in &in_messages {
        let seen = alice
            .receives(ARRIVES, |stanza| {
                stanza.name() == "message"
                    && stanza
                        .children()
                        .any(|child| child.is(payload.name(), payload.ns().as_str()))
            })
            .await
            .unwrap_or_else(|| panic!("{payload:?} reaches the room"));
        assert!(!seen.children().any(|child| child.ns() == unlisted.ns()));
        passed.push(payload.ns());
    }
    passed.sort();
    assert_eq!(listed, passed);
}

/// The room lets every extension of its own server's accounts through but
/// those it authors, which no list of what is allowed can say. A room that
/// does not exist says nothing about its traffic.
#[tokio::test]
async fn the_room_keeps_no_list_for_its_own_servers_accounts() {
    let visit = Visit::start(&owner(true, true)).await;
    let mut alice = Client(visit.fixture.creator_with_waiting_room_off().await);
    let answer = traffic(&mut alice).await;
    assert_eq!(condition(&answer), Some("feature-not-implemented"));

    let mut bob = visit.visitor("bob").await;
    let query = Element::builder("query", DISCO_INFO_NS)
        .attr(attr!("node"), NODE_TRAFFIC)
        .build();
    let nowhere = bob
        .iq("get", "nowhere@muc.example.com", "nowhere", query)
        .await;
    assert_eq!(condition(&nowhere), Some("item-not-found"));
}

#[tokio::test]
async fn a_marker_the_room_cannot_take_is_refused_and_ends_nothing() {
    let visit = Visit::start(&owner(true, true)).await;
    let _alice = visit.fixture.creator_with_waiting_room_off().await;
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;
    let audio = contents(&[MediaKind::Audio]);
    publish(&mut bob, Some(audio.to_element())).await;
    bobs_presence(&mut bob).await;
    join_call(&mut bob.0, "visit").await;

    let crowded = Muji::with_contents(
        (0..5)
            .map(|n| MujiContent::new(format!("c{n}"), Creator::Initiator, MediaKind::Audio))
            .collect(),
    );
    let malformed = Element::builder("muji", NS_MUJI)
        .append(Element::builder("content", NS_MUJI).build())
        .build();
    for sent in [crowded.to_element(), malformed] {
        publish(&mut bob, Some(sent)).await;
        let refused = bobs_presence(&mut bob).await;
        assert_eq!(refused.attr("type"), Some("error"), "{refused:?}");
        assert_eq!(condition(&refused), Some("bad-request"));
        assert!(visit.in_call(&full_jid(&bob.0)), "a refusal is no leave");
    }
    // Leaving is a presence without the marker (XEP-0272 §Leaving).
    publish(&mut bob, None).await;
    assert_eq!(marker(&bobs_presence(&mut bob).await), None);
    assert!(!visit.in_call(&full_jid(&bob.0)));
}

#[tokio::test]
async fn a_visitor_is_held_when_it_tries_to_start_the_next_call() {
    let visit = Visit::start(&owner(true, true)).await;
    let mut alice = Client(visit.fixture.creator().await);
    join_call(&mut alice.0, "first").await;
    let first = visit.binding().await;
    let ended = jingle(&mut alice, MIXER, "first", Action::SessionTerminate, None).await;
    assert!(matches!(ended, Iq::Result { .. }), "{ended:?}");
    visit
        .fixture
        .manager
        .end_confirmed(&first, BindingEndReason::Completed)
        .await
        .expect("end the first call");
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;

    publish(&mut bob, Some(Muji::preparing().to_element())).await;
    let refused = bobs_presence(&mut bob).await;
    assert_eq!(refused.attr("type"), Some("error"));
    assert_eq!(condition(&refused), Some("forbidden"));

    let frames = join_call_response(&mut bob.0, "second").await;
    super::waiting_room_gate::assert_held(&frames, false);
}

/// Bob seated in the room and in its call under the session `visit`, where
/// LiveKit has him, so the room shows his marker.
pub(super) async fn bob_in_call(visit: &Visit) -> Client {
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;
    publish(&mut bob, Some(contents(&[MediaKind::Audio]).to_element())).await;
    bobs_presence(&mut bob).await;
    enters_media(visit, &mut bob).await;
    assert!(visit.in_call(&full_jid(&bob.0)));
    bob
}

pub(super) async fn hang_up(client: &mut Client, sid: &str, room: Option<&str>) -> Iq {
    jingle(client, MIXER, sid, Action::SessionTerminate, room).await
}

#[tokio::test]
async fn a_visitor_hangs_up_whatever_the_owner_switched_off_since() {
    for settings in [owner(true, true), owner(true, false), owner(false, true)] {
        let visit = Visit::start(&owner(true, true)).await;
        let mut alice = Client(visit.fixture.creator_with_waiting_room_off().await);
        join_call(&mut alice.0, "host").await;
        let mut bob = bob_in_call(&visit).await;
        while marker(&bobs_presence(&mut alice).await).is_none() {}
        visit.reload(&settings);

        let ended = hang_up(&mut bob, "visit", None).await;

        assert!(matches!(ended, Iq::Result { .. }), "{ended:?}");
        assert!(!visit.in_call(&full_jid(&bob.0)));
        assert!(visit.in_call(&full_jid(&alice.0)));
        // The others see it leave the call, not the room.
        let seen = bobs_presence(&mut alice).await;
        assert_eq!((seen.attr("type"), marker(&seen)), (None, None));
        // Its session is over: a second hang-up names nothing.
        let again = refusal(hang_up(&mut bob, "visit", None).await);
        assert_eq!(again.0, DefinedCondition::ItemNotFound);
    }
}

/// A kick takes the media away at once, so the hang-up that follows finds no
/// session, as a local member's does.
#[tokio::test]
async fn a_kicked_visitor_hangs_up_as_a_local_member_does() {
    let visit = Visit::start(&owner(true, true)).await;
    let mut alice = visit.fixture.creator_with_waiting_room_off().await;
    join_call(&mut alice, "host").await;
    let mut carol = Client(visit.fixture.client("carol").await);
    join_room(&mut carol.0, "carol").await;
    join_call(&mut carol.0, "visit").await;
    let mut bob = bob_in_call(&visit).await;

    let mut answers = Vec::new();
    for (nick, client) in [("carol", &mut carol), ("bob@other.example", &mut bob)] {
        set_role(&mut alice, nick, Role::None).await;
        answers.push(refusal(hang_up(client, "visit", None).await));
        assert!(!visit.in_call(&full_jid(&client.0)), "{nick}");
    }

    assert_eq!(answers[0], answers[1]);
    assert!(visit.in_call(&full_jid(&alice)));
}

/// A restarted server has lost which session is whose. A visitor seated
/// again names the room, as a local member's client does.
#[tokio::test]
async fn a_seated_visitor_hangs_up_a_session_this_process_did_not_record() {
    let visit = Visit::start(&owner(true, true)).await;
    let mut alice = visit.fixture.creator_with_waiting_room_off().await;
    join_call(&mut alice, "host").await;
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;
    let jid = full_jid(&bob.0);
    let identity = Identity::from_jid(jid.clone());
    let listed = identity.clone();
    // What reading the provider back leaves: a participant, no session.
    publish_authorized_call_participant_with(
        &visit.fixture.state,
        &call(),
        &identity,
        visit.seat(&jid).await,
        move |sfu| sfu.register_call_participant(&call(), &listed),
    )
    .await;
    assert!(visit.in_call(&jid));

    let ended = hang_up(&mut bob, "before-the-restart", Some(ROOM)).await;

    assert!(matches!(ended, Iq::Result { .. }), "{ended:?}");
    assert!(!visit.in_call(&jid));
}

#[tokio::test]
async fn a_visitor_ends_no_call_it_takes_no_part_in() {
    let visit = Visit::start(&owner(true, true)).await;
    let mut alice = visit.fixture.creator().await;
    join_call(&mut alice, "host").await;
    let mut eve = visit.visitor("eve").await;

    for (sid, room) in [
        ("host", Some(ROOM)),
        ("host", None),
        ("host", Some("nowhere@muc.example.com")),
        ("host", Some("den@muc.other.example")),
    ] {
        let refused = refusal(hang_up(&mut eve, sid, room).await);
        assert_eq!(refused.0, DefinedCondition::ItemNotFound, "{sid} {room:?}");
    }
    assert!(visit.in_call(&full_jid(&alice)));
}

/// Wait until `participant` has left the room's call.
pub(super) async fn leaves(visit: &Visit, participant: &FullJid) {
    let deadline = tokio::time::Instant::now() + ARRIVES;
    while visit.in_call(participant) {
        assert!(tokio::time::Instant::now() < deadline, "still in the call");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn a_visitor_that_is_removed_from_the_room_leaves_its_call_for_good() {
    for banned in [false, true] {
        let visit = Visit::start(&owner(true, true)).await;
        let mut alice = visit.fixture.creator_with_waiting_room_off().await;
        join_call(&mut alice, "host").await;
        let mut bob = bob_in_call(&visit).await;
        let jid = full_jid(&bob.0);

        if banned {
            ban(&mut alice, &jid.to_bare()).await;
        } else {
            set_role(&mut alice, "bob@other.example", Role::None).await;
        }

        leaves(&visit, &jid).await;
        assert!(visit.in_call(&full_jid(&alice)));
        let refused = join_call_response(&mut bob.0, "again").await;
        assert!(token(&refused).is_none(), "banned: {banned}: {refused:?}");
    }
}

#[tokio::test]
async fn a_visitor_whose_connection_ends_leaves_the_call() {
    let visit = Visit::start(&owner(true, true)).await;
    let mut alice = visit.fixture.creator_with_waiting_room_off().await;
    join_call(&mut alice, "host").await;
    let bob = bob_in_call(&visit).await;
    let jid = full_jid(&bob.0);

    bob.0.close().await.expect("close the stream");

    leaves(&visit, &jid).await;
    assert!(visit.in_call(&full_jid(&alice)));
}

async fn ban(moderator: &mut WsXmppClient, account: &BareJid) {
    let query = build_admin_items_query(&[AdminItem {
        jid: Some(account.clone()),
        nick: None,
        affiliation: Some(Affiliation::Outcast),
        role: None,
        reason: None,
    }]);
    let request = Iq::Set {
        from: None,
        to: Some(ROOM.parse().expect("room")),
        id: "ban".to_owned(),
        payload: query,
    };
    let answer = round_trip(moderator, request).await;
    assert!(matches!(answer, Iq::Result { .. }), "{answer:?}");
}

/// LiveKit's report about `jid`, as the shared SFU signs it.
pub(super) async fn report(
    app: &axum::Router,
    event: &str,
    jid: &FullJid,
    attributes: &ParticipantAttributes,
) {
    report_at(app, event, jid, attributes, chrono::Utc::now().timestamp()).await;
}

/// [`report`] of an event at `created_at`, in seconds since the epoch.
pub(super) async fn report_at(
    app: &axum::Router,
    event: &str,
    jid: &FullJid,
    attributes: &ParticipantAttributes,
    created_at: i64,
) {
    let status = deliver_audit_webhook(
        app,
        serde_json::json!({
            "event": event,
            "id": format!("EV_{event}"),
            "createdAt": created_at.to_string(),
            "room": {"name": ROOM, "sid": "RM_visit"},
            "participant": {
                "identity": jid.to_string(), "sid": "PA_visit", "attributes": attributes
            }
        }),
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::OK);
}

/// LiveKit's report that the call's room is closed.
pub(super) async fn room_finished(app: &axum::Router) {
    let status = deliver_audit_webhook(
        app,
        serde_json::json!({
            "event": "room_finished",
            "id": "EV_finished",
            // A report has whole seconds and must be after the last join.
            "createdAt": (chrono::Utc::now().timestamp() + 2).to_string(),
            "room": {"name": ROOM, "sid": "RM_visit"}
        }),
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::OK);
}

#[tokio::test]
async fn livekits_reports_about_a_visitor_are_the_owners() {
    let visit = Visit::start(&owner(true, true)).await;
    let app = livekit_application_router(Arc::clone(&visit.fixture.state));
    let mut alice = Client(visit.fixture.creator_with_waiting_room_off().await);
    join_call(&mut alice.0, "host").await;
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;
    publish(&mut bob, Some(contents(&[MediaKind::Audio]).to_element())).await;
    bobs_presence(&mut bob).await;
    let token = token(&join_call(&mut bob.0, "visit").await).expect("visitor token");
    let jid = full_jid(&bob.0);

    report(&app, "participant_joined", &jid, &token.attributes).await;
    while marker(&bobs_presence(&mut alice).await).is_none() {}
    report(&app, "participant_left", &jid, &token.attributes).await;

    // Everyone in the room is told, the visitor at its own connection too.
    for client in [&mut alice, &mut bob] {
        let seen = bobs_presence(client).await;
        assert_eq!((seen.attr("type"), marker(&seen)), (None, None));
    }
    assert!(!visit.in_call(&jid));
    let visits: Vec<_> = audit_records(&visit.fixture.database, &call())
        .await
        .into_iter()
        .filter_map(|record| match record.event() {
            CallAuditEvent::ParticipantJoined {
                subject: CallParticipant::Visitor(who),
                ..
            } => Some(("joined", who.account.to_string(), who.tenant.to_string())),
            CallAuditEvent::ParticipantLeft {
                subject: CallParticipant::Visitor(who),
                ..
            } => Some(("left", who.account.to_string(), who.tenant.to_string())),
            _ => None,
        })
        .collect();
    let bob = "bob@other.example".to_owned();
    let mut expected = vec![
        ("joined", bob.clone(), HOME.to_owned()),
        ("left", bob, HOME.to_owned()),
    ];
    if visits.first().is_some_and(|(event, ..)| *event == "left") {
        expected.reverse(); // The trail reads newest first.
    }
    assert_eq!(visits, expected);
    assert!(audit_records(&visit.home_database, &call())
        .await
        .is_empty());
}

#[tokio::test]
async fn the_owners_limits_apply_to_a_visitor() {
    let mut full = owner(true, true);
    full.calls
        .as_mut()
        .expect("calls")
        .max_participants_per_room = Some(2);
    let visit = Visit::start(&full).await;
    let mut alice = visit.fixture.creator_with_waiting_room_off().await;
    join_call(&mut alice, "host").await;
    let mut carol = visit.fixture.client("carol").await;
    join_room(&mut carol, "carol").await;
    join_call(&mut carol, "member").await;
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;
    let refused = jingle(&mut bob, MIXER, "full", Action::SessionInitiate, Some(ROOM)).await;
    assert_eq!(
        refusal(refused),
        (
            DefinedCondition::ResourceConstraint,
            "the call room is full".to_owned()
        )
    );

    let mut busy = owner(true, true);
    busy.calls.as_mut().expect("calls").max_concurrent_rooms = Some(1);
    let visit = Visit::start(&busy).await;
    let elsewhere = CallId::try_new("elsewhere@muc.example.com").expect("call");
    let other = visit.fixture.manager.admit(&elsewhere, true).await;
    other.expect("the tenant's one call");
    let _alice = visit.fixture.creator_with_waiting_room_off().await;
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;
    let refused = jingle(&mut bob, MIXER, "busy", Action::SessionInitiate, Some(ROOM)).await;
    assert_eq!(
        refusal(refused),
        (
            DefinedCondition::ResourceConstraint,
            "the server has no capacity for another call room".to_owned()
        )
    );
}

const CLOSED: &str = "visitors cannot join calls on this server";

#[tokio::test]
async fn switching_visitors_off_keeps_new_visitors_out() {
    let visit = Visit::start(&owner(true, true)).await;
    let mut alice = Client(visit.fixture.creator().await);
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;
    bobs_presence(&mut alice).await;
    visit.reload(&owner(true, false));

    let refused = jingle(&mut bob, MIXER, "late", Action::SessionInitiate, Some(ROOM)).await;
    assert_eq!(
        refusal(refused),
        (DefinedCondition::Forbidden, CLOSED.to_owned())
    );
    for sent in [Muji::preparing(), contents(&[MediaKind::Audio])] {
        publish(&mut bob, Some(sent.to_element())).await;
        let refused = bobs_presence(&mut bob).await;
        assert_eq!(refused.attr("type"), Some("error"), "{refused:?}");
        assert_eq!(condition(&refused), Some("forbidden"));
        let text = refused
            .children()
            .find(|child| child.name() == "error")
            .and_then(|error| error.children().find(|child| child.name() == "text"));
        assert_eq!(text.map(Element::text).as_deref(), Some(CLOSED));
    }
    // Neither the marker nor a call thread reached the room.
    let told = alice
        .receives(Duration::from_millis(500), |stanza| {
            matches!(stanza.name(), "presence" | "message")
        })
        .await;
    assert!(told.is_none(), "{told:?}");
}

#[tokio::test]
async fn switching_visitors_off_removes_nobody() {
    let visit = Visit::start(&owner(true, true)).await;
    let _alice = visit.fixture.creator_with_waiting_room_off().await;
    let mut bob = bob_in_call(&visit).await;
    visit.reload(&owner(true, false));

    // It turns its camera on: still in the call, still with its marker.
    let both = contents(&[MediaKind::Audio, MediaKind::Video]);
    publish(&mut bob, Some(both.to_element())).await;
    assert_eq!(marker(&bobs_presence(&mut bob).await), Some(both));
    assert!(visit.in_call(&full_jid(&bob.0)));

    // Once out, it stays out.
    let ended = hang_up(&mut bob, "visit", None).await;
    assert!(matches!(ended, Iq::Result { .. }), "{ended:?}");
    let refused = jingle(&mut bob, MIXER, "back", Action::SessionInitiate, Some(ROOM)).await;
    assert_eq!(refusal(refused).1, CLOSED);
}

#[tokio::test]
async fn a_switch_turned_off_during_the_setup_wins() {
    let visit = Visit::start(&owner(true, true)).await;
    let mut alice = visit.fixture.creator_with_waiting_room_off().await;
    join_call(&mut alice, "host").await;
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;
    let state = Arc::clone(&visit.fixture.state);
    // The SFU is asked who is there after the request was let in and before
    // its token is signed.
    visit.livekit.on_next_occupancy_probe(move || {
        reload_tenants(&state, &[owner(true, false), home(), third()]);
    });

    let refused = jingle(&mut bob, MIXER, "race", Action::SessionInitiate, Some(ROOM)).await;

    assert_eq!(
        refusal(refused),
        (DefinedCondition::Forbidden, CLOSED.to_owned())
    );
    assert!(!visit.in_call(&full_jid(&bob.0)));
}

/// Keeps the writer of a database busy until it is dropped.
pub(super) struct HeldWriter {
    _release: mpsc::Sender<()>,
}

impl HeldWriter {
    /// Blocks until the writer is held, from a thread of its own.
    fn hold(database: &Database) -> Self {
        let database = database.clone();
        let (started, running) = mpsc::channel();
        let (release, released) = mpsc::channel::<()>();
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime")
                .block_on(database.write(move |_| {
                    started.send(()).expect("the test waits");
                    let _ = released.recv();
                    Ok::<_, DatabaseError>(())
                }))
                .expect("hold the writer");
        });
        running.recv().expect("the writer is held");
        Self { _release: release }
    }
}

/// Bob asks to join while the owner's writer is held, from the last question
/// to the SFU until `meanwhile` drops it.
pub(super) async fn join_with_the_writer_held<F: Future<Output = ()>>(
    visit: &Visit,
    meanwhile: impl FnOnce(HeldWriter) -> F,
) -> (Client, Iq) {
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;
    let (send, held) = tokio::sync::oneshot::channel();
    let database = visit.fixture.database.clone();
    visit.livekit.on_next_occupancy_probe(move || {
        let _ = send.send(HeldWriter::hold(&database));
    });
    let answer = {
        let asked = jingle(&mut bob, MIXER, "race", Action::SessionInitiate, Some(ROOM));
        let turned = async {
            let writer = held.await.expect("the SFU was asked");
            // Until the request waits for the writer.
            tokio::time::sleep(Duration::from_millis(300)).await;
            meanwhile(writer).await;
        };
        tokio::join!(asked, turned).0
    };
    (bob, answer)
}

#[tokio::test]
async fn a_switch_turned_off_while_the_token_waits_to_be_signed_wins() {
    let visit = Visit::start(&owner(true, true)).await;
    let mut alice = visit.fixture.creator_with_waiting_room_off().await;
    join_call(&mut alice, "host").await;

    let (bob, refused) = join_with_the_writer_held(&visit, |writer| async {
        visit.reload(&owner(true, false));
        drop(writer);
    })
    .await;

    assert_eq!(
        refusal(refused),
        (DefinedCondition::Forbidden, CLOSED.to_owned())
    );
    assert!(!visit.in_call(&full_jid(&bob.0)));
}

#[tokio::test]
async fn a_switch_turned_off_while_the_token_waits_to_be_handed_out_wins() {
    let visit = Visit::start(&owner(true, true)).await;
    let mut alice = visit.fixture.creator_with_waiting_room_off().await;
    join_call(&mut alice, "host").await;

    let (bob, refused) = join_with_the_writer_held(&visit, |writer| async {
        // Held again once the token is signed, before it is confirmed.
        let database = visit.fixture.database.clone();
        let next = tokio::task::spawn_blocking(move || HeldWriter::hold(&database));
        tokio::time::sleep(Duration::from_millis(100)).await;
        drop(writer);
        let writer = next.await.expect("the writer is held again");
        visit.reload(&owner(true, false));
        drop(writer);
    })
    .await;

    assert_eq!(
        refusal(refused),
        (DefinedCondition::Forbidden, CLOSED.to_owned())
    );
    assert!(!visit.in_call(&full_jid(&bob.0)));
}

const ATTEMPTED: &str = "waddle.call.setup.attempted";
const FAILED: &str = "waddle.call.setup.failed";

#[tokio::test]
async fn a_visitors_call_setups_count_for_the_owner() {
    let metrics = waddle_xmpp::telemetry::test_support::acquire().await;
    let visit = Visit::start(&owner(true, true)).await;
    let mut alice = visit.fixture.creator_with_waiting_room_off().await;
    join_call(&mut alice, "host").await;
    let mut bob = visit.visitor("bob").await;
    let count = |name: &str, tenant: &str| {
        metrics
            .counter_sum(name, &[("tenant", tenant)])
            .unwrap_or(0)
    };
    let before = count(ATTEMPTED, OWNER);
    let failed = count(FAILED, OWNER);
    let home = count(ATTEMPTED, HOME);

    // Refused without a seat, then let in with one.
    let refused = jingle(
        &mut bob,
        MIXER,
        "early",
        Action::SessionInitiate,
        Some(ROOM),
    )
    .await;
    assert_eq!(refusal(refused).0, DefinedCondition::Forbidden);
    assert_eq!(count(FAILED, OWNER), failed + 1);
    bob.join(ROOM, "bob").await;
    join_call(&mut bob.0, "visit").await;

    assert_eq!(count(ATTEMPTED, OWNER), before + 2);
    assert_eq!(count(ATTEMPTED, HOME), home);
}

/// The Jingle requests one account may make of the mixers in 30 seconds.
const MAX_REQUESTS: usize = 60;

/// Send `request` once more than the limit allows and return the conditions
/// of the last answer within it and of the one over it, with how many call
/// setups each of the two counted as failed for the owner.
async fn flood(
    client: &mut Client,
    metrics: &waddle_xmpp::telemetry::test_support::MetricsTestGuard,
    request: &Element,
) -> [(Option<String>, u64); 2] {
    let failed = || {
        metrics
            .counter_sum(FAILED, &[("tenant", OWNER)])
            .unwrap_or(0)
    };
    let mut last = [(None, 0), (None, 0)];
    for _ in 0..=MAX_REQUESTS {
        let before = failed();
        let answer = client.iq("set", MIXER, "flood", request.clone()).await;
        let answered = condition(&answer).map(str::to_owned);
        last = [last[1].clone(), (answered, failed() - before)];
    }
    last
}

/// A Jingle payload that names `room`, or no room.
fn request(action: &str, room: Option<&str>) -> Element {
    let payload = Element::builder("jingle", NS_JINGLE)
        .attr(attr!("action"), action)
        .attr(attr!("sid"), "flood");
    match room {
        Some(room) => payload.append(
            Element::builder("muji", NS_MUJI)
                .attr(attr!("room"), room)
                .build(),
        ),
        None => payload,
    }
    .build()
}

/// The limit bounds the work a request may cause, so it comes before any of
/// it, as it does for a local member.
#[tokio::test]
async fn a_flood_of_call_requests_is_stopped_before_it_costs_the_owner_anything() {
    let metrics = waddle_xmpp::telemetry::test_support::acquire().await;
    let visit = Visit::start(&owner(true, true)).await;
    let _alice = visit.fixture.creator().await;
    let malformed = Element::builder("jingle", NS_JINGLE)
        .attr(attr!("action"), "session-initiate")
        .build();
    for (localpart, request, within, failures) in [
        ("malformed", malformed, "bad-request", 0),
        (
            "roomless",
            request("session-initiate", None),
            "bad-request",
            1,
        ),
        (
            "foreign",
            request("session-initiate", Some("den@muc.other.example")),
            "bad-request",
            1,
        ),
        (
            "info",
            request("session-info", Some(ROOM)),
            "item-not-found",
            0,
        ),
        (
            "transport",
            request("transport-info", Some(ROOM)),
            "item-not-found",
            0,
        ),
    ] {
        let mut account = visit.visitor(localpart).await;
        let [last, over] = flood(&mut account, &metrics, &request).await;
        assert_eq!(last, (Some(within.to_owned()), failures), "{localpart}");
        assert_eq!(
            over,
            (Some("policy-violation".to_owned()), 0),
            "{localpart}"
        );
    }

    visit.reload(&owner(true, false));
    let mut late = visit.visitor("late").await;
    let request = request("session-initiate", Some(ROOM));
    let [last, over] = flood(&mut late, &metrics, &request).await;
    assert_eq!(last, (Some("forbidden".to_owned()), 1));
    assert_eq!(over, (Some("policy-violation".to_owned()), 0));
}

/// A visitor has the whole limit, and a hang-up is outside it.
#[tokio::test]
async fn a_visitor_in_a_call_is_charged_once_for_each_request_and_not_for_its_hang_up() {
    let metrics = waddle_xmpp::telemetry::test_support::acquire().await;
    let visit = Visit::start(&owner(true, true)).await;
    let _alice = visit.fixture.creator_with_waiting_room_off().await;
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;
    let mut info = request("session-info", Some(ROOM));
    info.set_attr(minidom::rxml::Namespace::NONE, attr!("sid"), "visit");
    for _ in 1..MAX_REQUESTS {
        let answer = bob.iq("set", MIXER, "info", info.clone()).await;
        assert_ne!(condition(&answer), Some("policy-violation"), "{answer:?}");
    }
    // The last request within the limit.
    join_call(&mut bob.0, "visit").await;
    assert!(visit.in_call(&full_jid(&bob.0)));
    let over = bob.iq("set", MIXER, "over", info).await;
    assert_eq!(condition(&over), Some("policy-violation"));
    assert_eq!(
        metrics.counter_sum(
            "waddle.call.control.rate_limited",
            &[("surface", "muji_action")]
        ),
        Some(1)
    );

    let ended = hang_up(&mut bob, "visit", None).await;

    assert!(matches!(ended, Iq::Result { .. }), "{ended:?}");
    assert!(!visit.in_call(&full_jid(&bob.0)));
}

/// A hang-up that names no room of the owner costs nothing. Any other has the
/// room asked whether it seats the sender, so it is charged before that.
#[tokio::test]
async fn hang_ups_of_calls_the_sender_is_not_in_are_limited_once_they_cost_anything() {
    let metrics = waddle_xmpp::telemetry::test_support::acquire().await;
    let visit = Visit::start(&owner(true, true)).await;
    let mut alice = visit.fixture.creator().await;
    join_call(&mut alice, "host").await;
    let mut eve = visit.visitor("eve").await;

    // Refused from the words of the request alone.
    for room in [None, Some("den@muc.other.example")] {
        let [last, over] = flood(&mut eve, &metrics, &request("session-terminate", room)).await;
        assert_eq!(last, (Some("item-not-found".to_owned()), 0));
        assert_eq!(over, (Some("item-not-found".to_owned()), 0));
    }
    let hang_ups = request("session-terminate", Some(ROOM));
    let [last, over] = flood(&mut eve, &metrics, &hang_ups).await;
    assert_eq!(last, (Some("item-not-found".to_owned()), 0));
    assert_eq!(over, (Some("policy-violation".to_owned()), 0));
    assert!(visit.in_call(&full_jid(&alice)));
}

/// A session the visitor was taken out of, and one that is not its call's,
/// end nothing, but each has the owner's call looked up.
#[tokio::test]
async fn hang_ups_that_do_not_end_the_senders_call_are_limited() {
    let metrics = waddle_xmpp::telemetry::test_support::acquire().await;
    let visit = Visit::start(&owner(true, true)).await;
    let _alice = visit.fixture.creator_with_waiting_room_off().await;
    let mut bob = bob_in_call(&visit).await;

    let other = request("session-terminate", Some(ROOM));
    let [_, over] = flood(&mut bob, &metrics, &other).await;
    assert_eq!(over, (Some("policy-violation".to_owned()), 0));
    assert!(visit.in_call(&full_jid(&bob.0)));

    // The limit does not keep it in the call.
    let ended = hang_up(&mut bob, "visit", None).await;
    assert!(matches!(ended, Iq::Result { .. }), "{ended:?}");
    assert!(!visit.in_call(&full_jid(&bob.0)));
}

#[tokio::test]
async fn hang_ups_of_a_session_the_sender_was_kicked_from_are_limited() {
    let metrics = waddle_xmpp::telemetry::test_support::acquire().await;
    let visit = Visit::start(&owner(true, true)).await;
    let mut alice = visit.fixture.creator_with_waiting_room_off().await;
    join_call(&mut alice, "host").await;
    let mut bob = bob_in_call(&visit).await;
    set_role(&mut alice, "bob@other.example", Role::None).await;
    leaves(&visit, &full_jid(&bob.0)).await;

    let mut left = request("session-terminate", None);
    left.set_attr(minidom::rxml::Namespace::NONE, attr!("sid"), "visit");
    let [_, over] = flood(&mut bob, &metrics, &left).await;

    assert_eq!(over, (Some("policy-violation".to_owned()), 0));
    assert!(visit.in_call(&full_jid(&alice)));
}

#[tokio::test]
async fn a_mixer_does_not_touch_a_visitors_call_at_another_tenant() {
    let metrics = waddle_xmpp::telemetry::test_support::acquire().await;
    let failed = |tenant: &str| {
        metrics
            .counter_sum(FAILED, &[("tenant", tenant)])
            .unwrap_or(0)
    };
    let visit = Visit::start(&owner(true, true)).await;
    make_server_owner(&visit.fixture.state, "dave@third.example").await;
    let mut dave = Client(visit.fixture.client_at(THIRD, "dave").await);
    dave.join(DEN, "dave").await;
    unlock_created_room(&mut dave.0, DEN).await;
    set_room_level(&mut dave.0, &DEN.parse().expect("room"), "off").await;
    let mut bob = visit.visitor("bob").await;
    bob.join(DEN, "bob").await;
    let jid = full_jid(&bob.0);
    let den = CallId::try_new(DEN).expect("the third tenant's call");
    let joined = jingle(
        &mut bob,
        THIRD_MIXER,
        "den",
        Action::SessionInitiate,
        Some(DEN),
    )
    .await;
    assert!(matches!(joined, Iq::Result { .. }), "{joined:?}");
    assert!(visit.in_call_of(&den, &jid));

    // The visitor does own this session and this place in the call, but not
    // at this mixer.
    for action in [Action::SessionTerminate, Action::SessionInfo] {
        for (sid, room) in [("den", Some(DEN)), ("den", None), ("unknown", Some(DEN))] {
            let answer = jingle(&mut bob, MIXER, sid, action.clone(), room).await;
            assert_eq!(
                refusal(answer).0,
                DefinedCondition::ItemNotFound,
                "{action:?} {sid} {room:?}"
            );
            assert!(visit.in_call_of(&den, &jid), "{action:?} {sid} {room:?}");
        }
    }
    let before = (failed(OWNER), failed(THIRD));
    let answer = jingle(&mut bob, MIXER, "again", Action::SessionInitiate, Some(DEN)).await;
    assert_eq!(refusal(answer).0, DefinedCondition::BadRequest);
    assert!(visit.in_call_of(&den, &jid));
    // The refusal is the addressed mixer's, not the room's.
    assert_eq!((failed(OWNER), failed(THIRD)), (before.0 + 1, before.1));

    let ended = jingle(&mut bob, THIRD_MIXER, "den", Action::SessionTerminate, None).await;
    assert!(matches!(ended, Iq::Result { .. }), "{ended:?}");
    assert!(!visit.in_call_of(&den, &jid));
}

pub(super) const NS_SM: &str = "urn:xmpp:sm:3";

/// Let the stream of `client` be resumed for `seconds` after it is lost
/// (XEP-0198 §5), and return the id to resume it by.
pub(super) async fn resumable(client: &mut Client, seconds: &str) -> String {
    client
        .send(
            Element::builder("enable", NS_SM)
                .attr(attr!("resume"), "true")
                .attr(attr!("max"), seconds)
                .build(),
        )
        .await;
    let enabled = client
        .receives(ARRIVES, |stanza| {
            stanza.is("enabled", NS_SM) || stanza.is("failed", NS_SM)
        })
        .await
        .expect("an answer to <enable/>");
    enabled.attr("id").expect("a resumable stream").to_owned()
}

/// Lose the connection of `client` without closing its stream, and wait
/// until the server has noticed.
pub(super) async fn lose(visit: &Visit, client: Client) {
    let account = full_jid(&client.0).to_bare();
    drop(client);
    let deadline = tokio::time::Instant::now() + ARRIVES;
    while !account_resources(&visit.fixture.state, &account)
        .await
        .is_empty()
    {
        assert!(tokio::time::Instant::now() < deadline, "still connected");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn a_visitor_that_resumes_its_stream_is_still_in_the_call() {
    let visit = Visit::start(&owner(true, true)).await;
    let mut alice = Client(visit.fixture.creator_with_waiting_room_off().await);
    join_call(&mut alice.0, "host").await;
    let mut bob = bob_in_call(&visit).await;
    while marker(&bobs_presence(&mut alice).await).is_none() {}
    let jid = full_jid(&bob.0);
    let seat = visit.seat(&jid).await;
    let previd = resumable(&mut bob, "60").await;

    lose(&visit, bob).await;
    run_session_expiry_sweep(&visit.fixture.state).await;
    assert!(visit.in_call(&jid), "its window to resume is open");
    let mut bob = Client(visit.fixture.authenticated_at(HOME, "bob").await);
    bob.send(
        Element::builder("resume", NS_SM)
            .attr(attr!("previd"), previd.as_str())
            .attr(attr!("h"), "0")
            .build(),
    )
    .await;
    let resumed = bob
        .receives(ARRIVES, |stanza| {
            stanza.is("resumed", NS_SM) || stanza.is("failed", NS_SM)
        })
        .await
        .expect("an answer to <resume/>");
    assert!(resumed.is("resumed", NS_SM), "{resumed:?}");

    assert!(visit.in_call(&jid));
    assert_eq!(visit.seat(&jid).await, seat);
    let ended = round_trip(
        &mut bob.0,
        jingle_iq(
            &jid,
            MIXER.parse().expect("mixer"),
            "visit",
            Action::SessionTerminate,
            None,
        ),
    )
    .await;
    assert!(matches!(ended, Iq::Result { .. }), "{ended:?}");
    assert!(!visit.in_call(&jid));
    // The first the others hear of it: it left the call, not the room.
    let seen = bobs_presence(&mut alice).await;
    assert_eq!((seen.attr("type"), marker(&seen)), (None, None));
}

#[tokio::test]
async fn a_visitor_that_does_not_resume_in_time_leaves_the_call() {
    let visit = Visit::start(&owner(true, true)).await;
    let mut alice = Client(visit.fixture.creator_with_waiting_room_off().await);
    join_call(&mut alice.0, "host").await;
    let mut bob = bob_in_call(&visit).await;
    while marker(&bobs_presence(&mut alice).await).is_none() {}
    let jid = full_jid(&bob.0);
    resumable(&mut bob, "1").await;

    lose(&visit, bob).await;
    assert!(visit.in_call(&jid), "its window to resume is open");
    tokio::time::sleep(Duration::from_millis(1200)).await;
    run_session_expiry_sweep(&visit.fixture.state).await;

    assert!(!visit.in_call(&jid));
    assert!(visit.in_call(&full_jid(&alice.0)));
    let seen = bobs_presence(&mut alice).await;
    assert_eq!(seen.attr("type"), Some("unavailable"), "{seen:?}");
}

#[tokio::test]
async fn a_destroyed_room_takes_the_visitor_out_of_its_call_and_frees_its_place() {
    let mut settings = owner(true, true);
    settings.calls.as_mut().expect("calls").max_concurrent_rooms = Some(1);
    let visit = Visit::start(&settings).await;
    let app = livekit_application_router(Arc::clone(&visit.fixture.state));
    let mut alice = Client(visit.fixture.creator_with_waiting_room_off().await);
    // The visitor alone is in the call, which it started.
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;
    let token = token(&join_call(&mut bob.0, "visit").await).expect("visitor token");
    let jid = full_jid(&bob.0);
    report(&app, "participant_joined", &jid, &token.attributes).await;
    let elsewhere = CallId::try_new("elsewhere@muc.example.com").expect("call");
    let manager = &visit.fixture.manager;
    assert!(manager.admit(&elsewhere, true).await.is_err());

    let destroy = Element::builder("query", "http://jabber.org/protocol/muc#owner")
        .append(Element::builder("destroy", "http://jabber.org/protocol/muc#owner").build())
        .build();
    let destroyed = alice.iq("set", ROOM, "destroy", destroy).await;
    assert_eq!(destroyed.attr("type"), Some("result"), "{destroyed:?}");

    leaves(&visit, &jid).await;
    let told = bobs_presence(&mut bob).await;
    assert_eq!(told.attr("type"), Some("unavailable"), "{told:?}");
    let refused = refusal(hang_up(&mut bob, "visit", Some(ROOM)).await);
    assert_eq!(refused.0, DefinedCondition::ItemNotFound);
    let back = join_call_response(&mut bob.0, "back").await;
    assert!(self::token(&back).is_none(), "{back:?}");
    // LiveKit closes its room once the last participant is out.
    room_finished(&app).await;
    manager
        .admit(&elsewhere, true)
        .await
        .expect("the place of the ended call");
}

/// The operator removes the visitor's home from the server: its accounts
/// are disconnected, and nothing of them stays behind at the other tenants.
#[tokio::test]
async fn a_visitor_whose_home_is_removed_leaves_the_call() {
    let visit = Visit::start(&owner(true, true)).await;
    let mut alice = Client(visit.fixture.creator_with_waiting_room_off().await);
    join_call(&mut alice.0, "host").await;
    let bob = bob_in_call(&visit).await;
    while marker(&bobs_presence(&mut alice).await).is_none() {}

    remove_tenant(&visit.fixture.state, HOME, &[owner(true, true), third()]).await;

    leaves(&visit, &full_jid(&bob.0)).await;
    assert!(visit.in_call(&full_jid(&alice.0)));
    let seen = bobs_presence(&mut alice).await;
    assert_eq!(seen.attr("type"), Some("unavailable"), "{seen:?}");
}

/// A visitor may stay in the media after its home is removed. Once LiveKit
/// reports that it left, nothing of it holds the owner's call.
#[tokio::test]
async fn livekits_report_ends_the_visit_of_an_account_whose_home_is_removed() {
    let mut settings = owner(true, true);
    settings.calls.as_mut().expect("calls").max_concurrent_rooms = Some(1);
    let visit = Visit::start(&settings).await;
    let app = livekit_application_router(Arc::clone(&visit.fixture.state));
    let _alice = visit.fixture.creator_with_waiting_room_off().await;
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;
    let token = token(&join_call(&mut bob.0, "visit").await).expect("visitor token");
    let jid = full_jid(&bob.0);
    report(&app, "participant_joined", &jid, &token.attributes).await;
    resumable(&mut bob, "60").await;
    lose(&visit, bob).await;

    remove_tenant(&visit.fixture.state, HOME, &[settings, third()]).await;
    // A report has whole seconds. One from after the last join ends the call
    // when the last participant is out, without a `room_finished`.
    let left_at = chrono::Utc::now().timestamp() + 2;
    report_at(&app, "participant_left", &jid, &token.attributes, left_at).await;

    assert!(!visit.in_call(&jid));
    let elsewhere = CallId::try_new("elsewhere@muc.example.com").expect("call");
    let manager = &visit.fixture.manager;
    manager
        .admit(&elsewhere, true)
        .await
        .expect("the place of the ended call");
}
