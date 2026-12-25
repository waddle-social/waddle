//! XEP-0272 (Multiparty Jingle, "Muji") custom test suite.
//!
//! Per the project's "XEP custom test-suite hard rule"
//! (`CLAUDE.md`): every implemented XEP — including any advertised
//! compatibility/profile — MUST have a dedicated Rust custom test
//! suite. This file pins the wire shape of:
//!
//! 1. The `<muji xmlns='urn:xmpp:jingle:muji:0'/>` element in MUC
//!    presence (XEP-0272 §Joining, §Leaving, §Adding a Content
//!    Type).
//! 2. The Jingle session-initiate / session-accept embedding of
//!    `<muji room='…'/>` per XEP-0272 §Joining "Jingle
//!    session-initiate referencing a Muji conference".
//! 3. The participant's `<description/>` payload map is relayed
//!    verbatim; the server never synthesises payload-types.
//! 4. CallId convention for the Muji branch of the JingleHandler.
//! 5. When a room that holds call markers until the SFU has their
//!    senders tells of one call, and when of a new one.
//!
//! Room-actor-side semantics (originator multi-resource clearing,
//! join-replay) are covered by the `muc::room_actor::tests` lib
//! tests in this crate — those access private spawn helpers and
//! can't be reused from an integration test crate. This file
//! covers everything else conformantly.

use chrono::Duration;
use minidom::Element;
use std::sync::Arc;
use waddle_sfu::{
    AdminCallSite, ApiKey, ApiSecret, CallId, Identity, LiveKitSfu, MintGrant, SessionPublication,
    SfuConfig, SfuService, TurnHost, TurnSharedSecret, WebsocketUrl,
};
use waddle_xmpp::protocol::event::{OutboundEvent, StanzaContext};
use waddle_xmpp::protocol::handlers::jingle::{calls_mixer_jid, JingleHandler};
use waddle_xmpp::protocol::traits::IqHandler;
use waddle_xmpp::xep::xep0167::{opus_audio_description, MediaKind};
use waddle_xmpp::xep::xep0272::{find_muji, Creator, Muji, MujiContent, MujiParseError, NS_MUJI};
use waddle_xmpp::xep::xep_waddle_livekit_transport::WaddleLiveKitTransport;
use waddle_xmpp::Stanza;
use waddle_xmpp_core::OccupancySessionGeneration;
use xmpp_parsers::iq::Iq;
use xmpp_parsers::jingle::{
    Action, Content, ContentId, Creator as JingleCreator, Jingle, SessionId, Transport,
};
use xmpp_parsers::stanza_error::{DefinedCondition, ErrorType};

fn audio_video_muji() -> Muji {
    Muji::with_contents(vec![
        MujiContent::new("audio", Creator::Initiator, MediaKind::Audio),
        MujiContent::new("video", Creator::Initiator, MediaKind::Video),
    ])
}

// ── §Joining (presence shape) ──────────────────────────────────────────────

#[test]
fn ns_matches_xep_0272() {
    assert_eq!(NS_MUJI, "urn:xmpp:jingle:muji:0");
}

#[test]
fn preparing_only_round_trips_through_element() {
    let muji = Muji::preparing();
    let elem = muji.to_element();
    assert_eq!(elem.name(), "muji");
    assert_eq!(elem.ns(), NS_MUJI);
    assert!(elem.children().any(|c| c.name() == "preparing"));
    let reparsed = Muji::try_from(&elem).expect("preparing reparses");
    assert!(reparsed.preparing);
    assert!(reparsed.contents.is_empty());
    assert!(!reparsed.is_active(), "preparing alone is not active");
}

#[test]
fn multi_content_audio_video_round_trips() {
    let muji = audio_video_muji();
    let elem = muji.to_element();
    let reparsed = Muji::try_from(&elem).expect("contents reparse");
    assert_eq!(reparsed.contents.len(), 2);
    assert_eq!(reparsed.contents[0].name.0, "audio");
    assert_eq!(reparsed.contents[0].media, MediaKind::Audio);
    assert_eq!(reparsed.contents[1].name.0, "video");
    assert_eq!(reparsed.contents[1].media, MediaKind::Video);
    assert!(reparsed.is_active());
}

#[test]
fn room_attribute_round_trips() {
    let room: jid::BareJid = "room@muc.example.com".parse().unwrap();
    let muji = Muji::for_room(room.clone());
    let elem = muji.to_element();
    assert_eq!(elem.attr("room"), Some("room@muc.example.com"));
    let reparsed = Muji::try_from(&elem).expect("room attribute reparses");
    assert_eq!(reparsed.room.as_ref(), Some(&room));
}

#[test]
fn rejects_wrong_namespace() {
    let xml = "<muji xmlns='urn:xmpp:not-muji:0'/>";
    let elem: minidom::Element = xml.parse().unwrap();
    let err = Muji::try_from(&elem).expect_err("namespace mismatch");
    assert_eq!(err, MujiParseError::WrongElement);
}

#[test]
fn rejects_invalid_creator() {
    let xml = "<muji xmlns='urn:xmpp:jingle:muji:0'>\
                 <content creator='moderator' name='audio'>\
                   <description xmlns='urn:xmpp:jingle:apps:rtp:1' media='audio'/>\
                 </content>\
               </muji>";
    let elem: minidom::Element = xml.parse().unwrap();
    let err = Muji::try_from(&elem).expect_err("creator validation");
    assert!(matches!(err, MujiParseError::InvalidCreator(_)));
}

#[test]
fn rejects_invalid_media() {
    let xml = "<muji xmlns='urn:xmpp:jingle:muji:0'>\
                 <content creator='initiator' name='audio'>\
                   <description xmlns='urn:xmpp:jingle:apps:rtp:1' media='quantum'/>\
                 </content>\
               </muji>";
    let elem: minidom::Element = xml.parse().unwrap();
    let err = Muji::try_from(&elem).expect_err("media validation");
    assert!(matches!(err, MujiParseError::InvalidMedia(_)));
}

#[test]
fn rejects_missing_description() {
    let xml = "<muji xmlns='urn:xmpp:jingle:muji:0'>\
                 <content creator='initiator' name='audio'/>\
               </muji>";
    let elem: minidom::Element = xml.parse().unwrap();
    let err = Muji::try_from(&elem).expect_err("description required");
    assert!(matches!(err, MujiParseError::MissingDescription));
}

#[test]
fn ignores_non_muji_children() {
    // Real-world MUC presence often carries `<c xmlns='caps'/>`,
    // `<x xmlns='muc#user'/>`, etc. — the parser must not error
    // out on unrelated namespaces sitting next to `<preparing/>`.
    let xml = "<muji xmlns='urn:xmpp:jingle:muji:0'>\
                 <c xmlns='http://jabber.org/protocol/caps' node='x' ver='y' hash='sha-1'/>\
                 <preparing/>\
               </muji>";
    let elem: minidom::Element = xml.parse().unwrap();
    let muji = Muji::try_from(&elem).expect("foreign children ignored");
    assert!(muji.preparing);
}

#[test]
fn constructed_content_does_not_synthesise_payload_types() {
    // The server must not invent a codec map for a participant: a
    // content built without payload types re-emits a bare
    // `<description media='…'/>` (XEP-0167 §3.2).
    for (media, name) in [(MediaKind::Audio, "audio"), (MediaKind::Video, "video")] {
        let elem = Muji::with_contents(vec![MujiContent::new(name, Creator::Initiator, media)])
            .to_element();
        let desc = elem
            .children()
            .find(|c| c.name() == "content")
            .and_then(|content| content.children().find(|c| c.name() == "description"))
            .expect("description present");
        assert_eq!(desc.ns(), "urn:xmpp:jingle:apps:rtp:1");
        assert_eq!(desc.attr("media"), Some(media.as_str()));
        assert_eq!(desc.children().count(), 0, "no synthesised payload-type");
    }
}

#[test]
fn participant_payload_map_round_trips_unchanged_through_rebroadcast() {
    // XEP-0272: "When a client adds a payload ID to a content
    // description, it MUST have the same codec name and receiving
    // parameters as the corresponding entries in other participants'
    // payload maps". A speex PT 97 participant must be re-emitted as
    // authored, not rewritten to opus/VP8.
    let xml = "<muji xmlns='urn:xmpp:jingle:muji:0'>\
                 <content creator='initiator' name='audio'>\
                   <description xmlns='urn:xmpp:jingle:apps:rtp:1' media='audio'>\
                     <payload-type id='97' name='speex' clockrate='16000'/>\
                   </description>\
                 </content>\
               </muji>";
    let elem: Element = xml.parse().unwrap();
    let muji = Muji::try_from(&elem).expect("parses");
    let rebroadcast = Muji::try_from(&muji.to_element()).expect("rebroadcast reparses");
    let desc = rebroadcast.contents[0].description();
    let payloads: Vec<_> = desc.children().collect();
    assert_eq!(payloads.len(), 1);
    assert_eq!(payloads[0].attr("id"), Some("97"));
    assert_eq!(payloads[0].attr("name"), Some("speex"));
    assert_eq!(payloads[0].attr("clockrate"), Some("16000"));
    assert!(desc.children().all(|c| c.attr("name") != Some("opus")));
}

// ── §Joining (Jingle session-initiate embedding) ──────────────────────────

#[test]
fn find_muji_locates_muji_child_inside_jingle() {
    let xml = "<jingle xmlns='urn:xmpp:jingle:1' action='session-initiate' sid='r@muc'>\
                 <muji xmlns='urn:xmpp:jingle:muji:0' room='r@muc'/>\
                 <content creator='initiator' name='audio' senders='both'>\
                   <description xmlns='urn:xmpp:jingle:apps:rtp:1' media='audio'/>\
                 </content>\
               </jingle>";
    let elem: minidom::Element = xml.parse().unwrap();
    let muji_elem = find_muji(&elem).expect("muji child located");
    let muji = Muji::try_from(muji_elem).expect("typed Muji parses");
    assert_eq!(
        muji.room.as_ref().map(|j| j.to_string()),
        Some("r@muc".to_string())
    );
}

#[test]
fn find_muji_returns_none_when_absent() {
    let xml = "<jingle xmlns='urn:xmpp:jingle:1' action='session-initiate' sid='c1'>\
                 <content creator='initiator' name='audio'>\
                   <description xmlns='urn:xmpp:jingle:apps:rtp:1' media='audio'/>\
                 </content>\
               </jingle>";
    let elem: minidom::Element = xml.parse().unwrap();
    assert!(
        find_muji(&elem).is_none(),
        "1:1 Jingle without <muji/> must not match"
    );
}

#[test]
fn find_muji_returns_none_for_wrong_namespace_child() {
    // A child element NAMED `muji` but in a different namespace
    // must not be matched — defends against squatting on the local
    // name in unrelated extensions.
    let xml = "<jingle xmlns='urn:xmpp:jingle:1' action='session-initiate' sid='c1'>\
                 <muji xmlns='urn:xmpp:other-muji:0'/>\
               </jingle>";
    let elem: minidom::Element = xml.parse().unwrap();
    assert!(find_muji(&elem).is_none());
}

// ── CallId convention (Jingle-Muji uses room JID, NOT scoped_call_id) ─────

#[test]
fn muji_call_id_is_the_room_jid() {
    // Document the convention that
    // `JingleHandler::handle_muji_session_initiate` uses the bare
    // room JID as the SFU `CallId`. Every occupant who joins the
    // call via Muji therefore lands in the SAME LiveKit room —
    // distinct from the 1:1 path which scopes by
    // `(initiator_bare, sid)` to prevent collisions across
    // independent calls.
    let room: jid::BareJid = "general@muc.example.com".parse().unwrap();
    let call_id = CallId::try_new(room.to_string()).expect("room JID forms a valid CallId");
    assert_eq!(call_id.as_str(), "general@muc.example.com");
}

// ── §Leaving (empty Muji is the leave marker) ─────────────────────────────

#[test]
fn empty_muji_is_the_leave_marker() {
    // Per XEP-0272 §Leaving, absence of `<muji/>` from MUC presence
    // is itself the leave marker. A `<muji/>` element with neither
    // `<preparing/>` nor `<content/>` children parses to the
    // equivalent "leave" state (`Muji::is_empty() == true`).
    let xml = "<muji xmlns='urn:xmpp:jingle:muji:0'/>";
    let elem: minidom::Element = xml.parse().unwrap();
    let muji = Muji::try_from(&elem).expect("empty Muji reparses");
    assert!(muji.is_empty());
    assert!(!muji.is_active());
    assert!(!muji.preparing);
    assert!(muji.contents.is_empty());
}

#[test]
fn default_muji_is_empty() {
    // The `Default` impl is the storage-side "leave" state —
    // verifies that the lib test suite's `empty_muji()` helper
    // (in `muc::room_actor::tests`) produces a value that
    // `MucRoom::upsert_muji_presence` recognises as a leave.
    let muji = Muji::default();
    assert!(muji.is_empty());
    assert!(!muji.is_active());
}

// ── JingleHandler integration: Muji entry path through the federation guard ─

fn fixture_sfu() -> Arc<dyn SfuService> {
    fixture_livekit_sfu()
}

fn fixture_livekit_sfu() -> Arc<LiveKitSfu> {
    let cfg = SfuConfig {
        api_key: ApiKey::new("APIxxxxxxxx"),
        api_secret: ApiSecret::from_text("super-secret-secret-32-bytes-min")
            .expect("test secret meets min length"),
        webhook_api_key: None,
        webhook_secret: ApiSecret::from_text("super-secret-secret-32-bytes-min")
            .expect("test secret meets min length"),
        ws_url: WebsocketUrl::try_new("wss://livekit.test/".parse().unwrap()).unwrap(),
        turn_host: TurnHost::new("turn.test"),
        turn_tls_port: 443,
        turn_udp_port: 3478,
        turn_shared_secret: TurnSharedSecret::from_text("turn-secret"),
        token_ttl: Duration::seconds(3600),
        turn_ttl: Duration::seconds(3600),
    };
    Arc::new(LiveKitSfu::try_new(cfg).expect("LiveKitSfu init in test"))
}

const TEST_DOMAIN: &str = "waddle.test";
const TEST_INITIATOR: &str = "alice@waddle.test/desktop";

fn test_full_jid() -> jid::FullJid {
    TEST_INITIATOR.parse().unwrap()
}

fn test_occupant_session() -> OccupancySessionGeneration {
    static SESSION: std::sync::OnceLock<OccupancySessionGeneration> = std::sync::OnceLock::new();
    *SESSION.get_or_init(OccupancySessionGeneration::mint)
}

fn ctx<'a>(jid: &'a jid::FullJid) -> StanzaContext<'a> {
    // Mirrors the grants the websocket layer's Muji gate derives for
    // a voiced (role ≥ participant) occupant.
    StanzaContext {
        participant_registration: Some(waddle_sfu::ParticipantRegistrationExpectation::absent()),
        domain: TEST_DOMAIN,
        full_jid: jid,
        occupant_session: Some(test_occupant_session()),
        muc_domain: Some("muc.waddle.test"),
        calls: &waddle_sfu::TenantCallsPolicy::UNRESTRICTED,
        tenant: waddle_xmpp::telemetry::attributes::TenantLabel::UNKNOWN,
        media_capabilities: Some(waddle_sfu::MediaCapabilities::from_muc_voice(
            waddle_xmpp_core::types::Voice::Voiced,
        )),
    }
}

/// Build a Muji-bearing Jingle session-initiate IQ. The wire shape
/// matches XEP-0272 §Joining: a standard `<jingle action='session-
/// initiate'>` carrying a `<content/>` plus a `<muji room='…'/>`
/// sibling that pins it to a specific MUC room.
fn muji_session_initiate_iq(initiator: &str, responder: &str, room: &str, sid: &str) -> Iq {
    let mut content = Content::new(JingleCreator::Initiator, ContentId("audio".into()));
    content.description = Some(xmpp_parsers::jingle::Description::Rtp(
        opus_audio_description(),
    ));
    content.transport = Some(Transport::Unknown(
        WaddleLiveKitTransport::Request.to_element(),
    ));
    let mut jingle = Jingle::new(Action::SessionInitiate, SessionId(sid.into()));
    jingle.initiator = Some(initiator.parse().unwrap());
    jingle.contents.push(content);
    let muji = Muji {
        room: Some(room.parse().expect("test room is a valid bare JID")),
        preparing: false,
        contents: vec![MujiContent::new(
            "audio",
            Creator::Initiator,
            MediaKind::Audio,
        )],
    };
    // xmpp_parsers' Jingle struct exposes no API for arbitrary child
    // elements, so we serialise to a minidom Element and graft the
    // <muji/> child in. This produces the exact wire shape the chat
    // client emits via the wasm bridge.
    let mut jingle_elem: Element = jingle.into();
    jingle_elem.append_child(muji.to_element());
    Iq::Set {
        from: Some(initiator.parse().unwrap()),
        to: Some(responder.parse().unwrap()),
        id: format!("muji-{sid}"),
        payload: jingle_elem,
    }
}

fn muji_session_terminate_iq(initiator: &str, responder: &str, room: &str, sid: &str) -> Iq {
    let mut jingle = Jingle::new(Action::SessionTerminate, SessionId(sid.into()));
    jingle.initiator = Some(initiator.parse().unwrap());
    // XEP-0272 only mandates the `<muji room='…'/>` marker; no
    // contents required for terminate.
    let muji = Muji {
        room: Some(room.parse().expect("test room is a valid bare JID")),
        preparing: false,
        contents: vec![],
    };
    let mut jingle_elem: Element = jingle.into();
    jingle_elem.append_child(muji.to_element());
    Iq::Set {
        from: Some(initiator.parse().unwrap()),
        to: Some(responder.parse().unwrap()),
        id: format!("muji-term-{sid}"),
        payload: jingle_elem,
    }
}

fn has_feature_not_implemented(events: &[OutboundEvent]) -> bool {
    events.iter().any(|ev| match ev {
        OutboundEvent::SendStanza(stanza) => match stanza.as_ref() {
            Stanza::Iq(reply) => matches!(
                reply.as_ref(),
                Iq::Error { error, .. }
                    if error.defined_condition == DefinedCondition::FeatureNotImplemented
            ),
            _ => false,
        },
        _ => false,
    })
}

fn first_error_condition(events: &[OutboundEvent]) -> Option<DefinedCondition> {
    events.iter().find_map(|ev| {
        let OutboundEvent::SendStanza(stanza) = ev else {
            return None;
        };
        let Stanza::Iq(reply) = stanza.as_ref() else {
            return None;
        };
        let Iq::Error { error, .. } = reply.as_ref() else {
            return None;
        };
        Some(error.defined_condition.clone())
    })
}

fn first_error_application_condition(events: &[OutboundEvent]) -> Option<&Element> {
    events.iter().find_map(|ev| {
        let OutboundEvent::SendStanza(stanza) = ev else {
            return None;
        };
        let Stanza::Iq(reply) = stanza.as_ref() else {
            return None;
        };
        let Iq::Error { error, .. } = reply.as_ref() else {
            return None;
        };
        error.other.as_ref()
    })
}

fn has_session_accept_to(events: &[OutboundEvent], expected_to: &str) -> bool {
    session_accept_payload_to(events, expected_to).is_some()
}

fn session_accept_payload_to<'a>(
    events: &'a [OutboundEvent],
    expected_to: &str,
) -> Option<&'a Element> {
    events.iter().find_map(|ev| {
        let OutboundEvent::SendStanza(stanza) = ev else {
            return None;
        };
        let Stanza::Iq(boxed) = stanza.as_ref() else {
            return None;
        };
        let Iq::Set { payload, to, .. } = boxed.as_ref() else {
            return None;
        };
        (to.as_ref().is_some_and(|j| j.to_string() == expected_to)
            && payload.name() == "jingle"
            && payload.attr("action") == Some("session-accept"))
        .then_some(payload)
    })
}

#[test]
fn local_muji_mixer_jid_passes_federation_guard() {
    // XEP-0272 §Joining: a Jingle session-initiate addressed to the
    // local SFU mixer (`calls.<server-domain>`, Waddle's synthetic
    // component JID for disambiguating Muji from P2P on the
    // dispatcher) must reach `handle_muji_session_initiate`. The
    // server is the conference focus and replies with a
    // server-initiated session-accept per XEP-0166 §6.3 (IQ-result
    // ack on the initiate IQ, separate `<iq type='set'>` carrying
    // the session-accept).
    let iq = muji_session_initiate_iq(
        TEST_INITIATOR,
        &calls_mixer_jid(TEST_DOMAIN).to_string(),
        "room@muc.waddle.test",
        "muji-1",
    );
    let jid = test_full_jid();
    let handler = JingleHandler::new(fixture_sfu());
    let events = handler.handle(&iq, &ctx(&jid));

    assert!(
        !has_feature_not_implemented(&events),
        "local mixer must not be misclassified as federation: {events:?}",
    );
    assert!(
        has_session_accept_to(&events, TEST_INITIATOR),
        "expected Muji session-accept addressed to initiator: {events:?}",
    );
}

#[test]
fn only_the_configured_muc_service_can_receive_room_call_tokens() {
    let jid = test_full_jid();
    let handler = JingleHandler::new(fixture_sfu());
    let context = StanzaContext {
        muc_domain: Some("conference.waddle.test"),
        ..ctx(&jid)
    };
    let join = |room, sid| {
        let iq = muji_session_initiate_iq(TEST_INITIATOR, "calls.waddle.test", room, sid);
        handler.handle(&iq, &context)
    };
    let accepted = join("room@conference.waddle.test", "configured");
    assert!(
        has_session_accept_to(&accepted, TEST_INITIATOR),
        "{accepted:?}"
    );
    let denied = join("room@muc.waddle.test", "derived");
    assert_eq!(
        first_error_condition(&denied),
        Some(DefinedCondition::BadRequest)
    );
}

#[test]
fn local_muji_session_accept_uses_focus_responder_without_initiator_attr() {
    // XEP-0166 only recommends echoing `initiator` on actions sent
    // by the responder. The Muji focus is the authenticated sender
    // of the server-initiated session-accept, so the conformant and
    // least ambiguous identity signal is `responder='calls.<domain>'`.
    let iq = muji_session_initiate_iq(
        TEST_INITIATOR,
        &calls_mixer_jid(TEST_DOMAIN).to_string(),
        "room@muc.waddle.test",
        "muji-focus-responder",
    );
    let jid = test_full_jid();
    let handler = JingleHandler::new(fixture_sfu());
    let events = handler.handle(&iq, &ctx(&jid));
    let accept = session_accept_payload_to(&events, TEST_INITIATOR)
        .unwrap_or_else(|| panic!("expected Muji session-accept: {events:?}"));

    assert_eq!(
        accept.attr("responder"),
        Some("calls.waddle.test"),
        "Muji session-accept must identify the conference focus as responder",
    );
    assert_eq!(
        accept.attr("initiator"),
        None,
        "Muji session-accept should not copy the client's initiator attr",
    );
}

#[test]
fn local_muji_mixer_jid_with_resource_passes_federation_guard() {
    // The mixer JID's bare form is the policy gate. A `to=` with a
    // resource (`calls.<domain>/anything`) must still be accepted —
    // both `is_local_jingle_peer` and the downstream Muji-handler
    // mixer check use `.to_bare()` to compare, so the resource is
    // semantically irrelevant.
    let iq = muji_session_initiate_iq(
        TEST_INITIATOR,
        "calls.waddle.test/focus",
        "room@muc.waddle.test",
        "muji-resourced",
    );
    let jid = test_full_jid();
    let handler = JingleHandler::new(fixture_sfu());
    let events = handler.handle(&iq, &ctx(&jid));

    assert!(
        !has_feature_not_implemented(&events),
        "mixer JID with resource must be treated as the bare mixer: {events:?}",
    );
    assert!(
        has_session_accept_to(&events, TEST_INITIATOR),
        "expected Muji session-accept: {events:?}",
    );
}

#[test]
fn foreign_mixer_jid_is_rejected_as_federation() {
    // The local-mixer carve-out is scoped to `ctx.domain`. A
    // `calls.<other-host>` JID is a remote-server mixer and must
    // still be rejected by the federation guard — otherwise a local
    // user could mint LiveKit tokens scoped to an attacker-supplied
    // SFU room id by addressing a foreign-looking mixer.
    let iq = muji_session_initiate_iq(
        TEST_INITIATOR,
        "calls.other.test",
        "room@muc.other.test",
        "muji-foreign",
    );
    let jid = test_full_jid();
    let handler = JingleHandler::new(fixture_sfu());
    let events = handler.handle(&iq, &ctx(&jid));

    assert_eq!(
        first_error_condition(&events),
        Some(DefinedCondition::FeatureNotImplemented),
        "foreign-domain mixer JID must remain rejected: {events:?}",
    );
}

#[test]
fn muji_with_foreign_room_jid_is_rejected_as_bad_request() {
    // Payload gate (distinct from the peer-JID federation guard):
    // even when the IQ is correctly addressed to the LOCAL mixer,
    // the `<muji room='…'/>` JID must reference a room on this
    // tenant's configured MUC service. Otherwise a local
    // user could pollute our LiveKit namespace with arbitrary
    // attacker-supplied call ids and register themselves into a
    // participant registry keyed by a foreign room JID.
    let iq = muji_session_initiate_iq(
        TEST_INITIATOR,
        &calls_mixer_jid(TEST_DOMAIN).to_string(),
        "room@muc.other.test",
        "muji-foreign-room",
    );
    let jid = test_full_jid();
    let handler = JingleHandler::new(fixture_sfu());
    let events = handler.handle(&iq, &ctx(&jid));

    assert_eq!(
        first_error_condition(&events),
        Some(DefinedCondition::BadRequest),
        "Muji with non-local room must be rejected with bad-request: {events:?}",
    );
}

#[test]
fn muji_session_terminate_to_local_mixer_passes_federation_guard() {
    // Session-terminate on the Muji branch must traverse the same
    // relaxed federation guard. The handler responds with an
    // IQ-result per XEP-0166 §6.7 — not an error.
    let iq = muji_session_terminate_iq(
        TEST_INITIATOR,
        &calls_mixer_jid(TEST_DOMAIN).to_string(),
        "room@muc.waddle.test",
        "muji-1",
    );
    let jid = test_full_jid();
    let sfu = fixture_sfu();
    let call_id = CallId::try_new("room@muc.waddle.test").expect("valid room call id");
    sfu.register_call_participant_with_session(
        &call_id,
        &waddle_sfu::Identity::from_jid(jid.clone()),
        &waddle_sfu::SessionBinding::try_new("muji-1").expect("session binding"),
        test_occupant_session(),
    );
    let handler = JingleHandler::new(sfu);
    let events = handler.handle(&iq, &ctx(&jid));

    assert!(
        !has_feature_not_implemented(&events),
        "session-terminate to local mixer must not trip federation guard: {events:?}",
    );
    // The terminate path emits an IQ-result ack; assert at least one
    // SendStanza that is NOT an error reply.
    let saw_non_error_reply = events.iter().any(|ev| {
        let OutboundEvent::SendStanza(stanza) = ev else {
            return false;
        };
        let Stanza::Iq(reply) = stanza.as_ref() else {
            return false;
        };
        !matches!(reply.as_ref(), Iq::Error { .. })
    });
    assert!(
        saw_non_error_reply,
        "expected non-error reply to session-terminate: {events:?}",
    );
}

// ── Admin-evict bridge (XMPP teardown → LiveKit RemoveParticipant) ───────

/// Recording admin client: captures every admin invocation so the
/// test can assert the XMPP teardown path correctly mirrors itself
/// onto LiveKit's REST surface. The production
/// [`waddle_sfu::LiveKitSfu::try_new`] uses a reqwest-backed client;
/// tests swap that out via [`waddle_sfu::LiveKitSfu::with_admin`].
#[derive(Default)]
struct RecordingAdmin {
    remove_calls: std::sync::Mutex<Vec<(waddle_sfu::CallId, waddle_sfu::Identity)>>,
    delete_calls: std::sync::Mutex<Vec<waddle_sfu::CallId>>,
}

impl RecordingAdmin {
    fn remove_snapshot(&self) -> Vec<(waddle_sfu::CallId, waddle_sfu::Identity)> {
        self.remove_calls.lock().expect("recording lock").clone()
    }

    fn delete_snapshot(&self) -> Vec<waddle_sfu::CallId> {
        self.delete_calls.lock().expect("recording lock").clone()
    }
}

impl waddle_sfu::LiveKitAdmin for RecordingAdmin {
    fn list_rooms(
        &self,
        _site: AdminCallSite,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<Vec<waddle_sfu::ListedRoom>, waddle_sfu::SfuError>,
                > + Send
                + '_,
        >,
    > {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn remove_participant<'a>(
        &'a self,
        _site: AdminCallSite,
        room: &'a waddle_sfu::CallId,
        identity: &'a waddle_sfu::Identity,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<(), waddle_sfu::SfuError>> + Send + 'a>,
    > {
        let room = room.clone();
        let identity = identity.clone();
        Box::pin(async move {
            self.remove_calls
                .lock()
                .expect("recording lock")
                .push((room, identity));
            Ok(())
        })
    }

    fn delete_room<'a>(
        &'a self,
        _site: AdminCallSite,
        room: &'a waddle_sfu::CallId,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<(), waddle_sfu::SfuError>> + Send + 'a>,
    > {
        let room = room.clone();
        Box::pin(async move {
            self.delete_calls.lock().expect("recording lock").push(room);
            Ok(())
        })
    }

    fn update_participant<'a>(
        &'a self,
        _site: AdminCallSite,
        _room: &'a waddle_sfu::CallId,
        _identity: &'a waddle_sfu::Identity,
        _capabilities: waddle_sfu::MediaCapabilities,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<(), waddle_sfu::SfuError>> + Send + 'a>,
    > {
        // These Muji teardown tests don't exercise mid-call grant
        // updates; accept and ignore.
        Box::pin(async move { Ok(()) })
    }

    fn room_publications<'a>(
        &'a self,
        _: AdminCallSite,
        _: &'a CallId,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<Vec<waddle_sfu::ParticipantPublications>, waddle_sfu::SfuError>,
                > + Send
                + 'a,
        >,
    > {
        panic!("unexpected call publication listing")
    }

    fn mute_published_track<'a>(
        &'a self,
        _: AdminCallSite,
        _: &'a CallId,
        _: &'a Identity,
        _: &'a waddle_sfu::TrackSid,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<waddle_sfu::TrackMuteOutcome, waddle_sfu::SfuError>,
                > + Send
                + 'a,
        >,
    > {
        panic!("unexpected track mute")
    }

    fn room_occupancy<'a>(
        &'a self,
        _site: AdminCallSite,
        _room: &'a waddle_sfu::CallId,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<waddle_sfu::RoomOccupancy, waddle_sfu::SfuError>,
                > + Send
                + 'a,
        >,
    > {
        // These Muji teardown tests don't exercise the reconciliation
        // backstop; report an empty room.
        Box::pin(async move { Ok(waddle_sfu::RoomOccupancy::default()) })
    }
}

fn fixture_sfu_with_admin(admin: Arc<RecordingAdmin>) -> Arc<dyn SfuService> {
    let cfg = SfuConfig {
        api_key: ApiKey::new("APIxxxxxxxx"),
        api_secret: ApiSecret::from_text("super-secret-secret-32-bytes-min")
            .expect("test secret meets min length"),
        webhook_api_key: None,
        webhook_secret: ApiSecret::from_text("super-secret-secret-32-bytes-min")
            .expect("test secret meets min length"),
        ws_url: WebsocketUrl::try_new("wss://livekit.test/".parse().unwrap()).unwrap(),
        turn_host: TurnHost::new("turn.test"),
        turn_tls_port: 443,
        turn_udp_port: 3478,
        turn_shared_secret: TurnSharedSecret::from_text("turn-secret"),
        token_ttl: Duration::seconds(3600),
        turn_ttl: Duration::seconds(3600),
    };
    Arc::new(LiveKitSfu::with_admin(
        cfg,
        admin as Arc<dyn waddle_sfu::LiveKitAdmin>,
    ))
}

async fn drain_spawned_admin_tasks() {
    // The spawn from `LiveKitSfu::unregister_call_participant` lands
    // on the current tokio runtime; a handful of cooperative yields
    // is more than enough to let the recording mock complete its
    // mutex pushes.
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
async fn muji_session_terminate_evicts_participant_via_livekit_admin() {
    // XMPP teardown must mirror onto LiveKit's REST admin surface,
    // not rely on the SFU's DTLS read-timeout to detect the dead
    // PeerConnection. Without this, kubectl logs show "dtls timeout"
    // warnings on every hangup and the room object lingers until
    // `empty_timeout` (LK default 5 min) — visible in production as
    // a stuck call indicator in the chat UI.
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = fixture_sfu_with_admin(Arc::clone(&admin));

    // Pre-register so the call is non-empty at terminate time — the
    // sequence under test is "join, then terminate", which is what
    // the chat client does via session-initiate + session-terminate.
    let room_jid_str = "room@muc.waddle.test";
    let call_id = CallId::try_new(room_jid_str).expect("valid call id");
    let initiator = test_full_jid();
    sfu.register_call_participant_with_session(
        &call_id,
        &waddle_sfu::Identity::from_jid(initiator.clone()),
        &waddle_sfu::SessionBinding::try_new("muji-1").expect("session binding"),
        test_occupant_session(),
    );

    let iq = muji_session_terminate_iq(
        TEST_INITIATOR,
        &calls_mixer_jid(TEST_DOMAIN).to_string(),
        room_jid_str,
        "muji-1",
    );
    let handler = JingleHandler::new(sfu);
    let _events = handler.handle(&iq, &ctx(&initiator));
    drain_spawned_admin_tasks().await;

    let removes = admin.remove_snapshot();
    assert_eq!(
        removes.len(),
        1,
        "session-terminate must trigger exactly one LiveKit RemoveParticipant; got {removes:?}",
    );
    assert_eq!(removes[0].0.as_str(), room_jid_str);
    assert_eq!(
        removes[0].1.as_livekit_identity(),
        TEST_INITIATOR,
        "RemoveParticipant identity must match the Jingle session-terminate sender",
    );

    // The initiator was the only registered participant, so the call
    // transitions to `CallState::Ended` and DeleteRoom should also
    // fire — collapsing LK's empty-room TTL window to zero.
    let deletes = admin.delete_snapshot();
    assert_eq!(
        deletes.len(),
        1,
        "last-participant terminate must also trigger DeleteRoom; got {deletes:?}",
    );
    assert_eq!(deletes[0].as_str(), room_jid_str);
}

#[tokio::test]
async fn muji_session_terminate_skips_delete_room_when_call_still_has_participants() {
    // Bob's terminate while alice is still in the call must NOT
    // trigger DeleteRoom — only the per-participant evict.
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = fixture_sfu_with_admin(Arc::clone(&admin));

    let room_jid_str = "room@muc.waddle.test";
    let call_id = CallId::try_new(room_jid_str).expect("valid call id");
    let alice = test_full_jid();
    let bob: jid::FullJid = "bob@waddle.test/desktop".parse().unwrap();
    sfu.register_call_participant(&call_id, &waddle_sfu::Identity::from_jid(alice.clone()));
    sfu.register_call_participant_with_session(
        &call_id,
        &waddle_sfu::Identity::from_jid(bob.clone()),
        &waddle_sfu::SessionBinding::try_new("muji-2").expect("session binding"),
        test_occupant_session(),
    );

    let iq = muji_session_terminate_iq(
        &bob.to_string(),
        &calls_mixer_jid(TEST_DOMAIN).to_string(),
        room_jid_str,
        "muji-2",
    );
    let handler = JingleHandler::new(sfu);
    let _events = handler.handle(&iq, &ctx(&bob));
    drain_spawned_admin_tasks().await;

    let removes = admin.remove_snapshot();
    assert_eq!(removes.len(), 1);
    assert_eq!(removes[0].1.as_livekit_identity(), bob.to_string());

    let deletes = admin.delete_snapshot();
    assert!(
        deletes.is_empty(),
        "DeleteRoom must not fire while the call still has participants; got {deletes:?}",
    );
}

#[tokio::test]
async fn muji_unknown_participant_terminate_returns_unknown_session_without_admin_calls() {
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = fixture_sfu_with_admin(Arc::clone(&admin));
    let room_jid_str = "room@muc.waddle.test";
    let call_id = CallId::try_new(room_jid_str).expect("valid call id");
    let alice = test_full_jid();
    let bob: jid::FullJid = "bob@waddle.test/desktop".parse().unwrap();

    sfu.register_call_participant(&call_id, &waddle_sfu::Identity::from_jid(alice.clone()));

    let iq = muji_session_terminate_iq(
        &bob.to_string(),
        &calls_mixer_jid(TEST_DOMAIN).to_string(),
        room_jid_str,
        "muji-unknown-terminate",
    );
    let handler = JingleHandler::new(sfu);
    let events = handler.handle(&iq, &ctx(&bob));
    drain_spawned_admin_tasks().await;

    assert_eq!(
        first_error_condition(&events),
        Some(DefinedCondition::ItemNotFound),
        "unknown Muji terminator must get item-not-found/unknown-session: {events:?}",
    );
    assert!(
        first_error_application_condition(&events).is_some_and(|condition| {
            condition.name() == "unknown-session"
                && condition.ns() == waddle_xmpp::xep::xep0166::NS_JINGLE_ERRORS
        }),
        "unknown Muji terminate must include the XEP-0166 unknown-session application condition"
    );
    assert!(
        admin.remove_snapshot().is_empty(),
        "unknown Muji terminator must not schedule RemoveParticipant",
    );
    assert!(
        admin.delete_snapshot().is_empty(),
        "unknown Muji terminator must not schedule DeleteRoom",
    );
}

// ── Role-derived media grants in the minted LiveKit token ──────────

/// Decoded `video` grant claim of a minted LiveKit join JWT.
#[derive(serde::Deserialize)]
struct DecodedVideoGrant {
    #[serde(rename = "canPublish")]
    can_publish: bool,
    #[serde(rename = "canSubscribe")]
    can_subscribe: bool,
    #[serde(rename = "canPublishData")]
    can_publish_data: bool,
}

#[derive(serde::Deserialize)]
struct DecodedClaims {
    video: DecodedVideoGrant,
}

/// The issued LiveKit token of the Muji session-accept.
fn accepted_token(events: &[OutboundEvent]) -> String {
    let accept = session_accept_payload_to(events, TEST_INITIATOR)
        .unwrap_or_else(|| panic!("expected Muji session-accept: {events:?}"));
    let jingle = Jingle::try_from(accept.clone()).expect("session-accept parses as jingle");
    let content = jingle.contents.first().expect("accept carries content");
    let Some(Transport::Unknown(elem)) = &content.transport else {
        panic!("content missing Waddle transport");
    };
    let WaddleLiveKitTransport::Issued(issued) =
        WaddleLiveKitTransport::try_from(elem).expect("transport parses")
    else {
        panic!("server must issue the transport");
    };
    issued.token.as_str().to_owned()
}

/// Decode a minted token's claims with the fixture signing secret.
fn decode_token<T: serde::de::DeserializeOwned>(token: &str) -> T {
    let mut validation = jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::HS256);
    validation.set_required_spec_claims::<&str>(&[]);
    let key = jsonwebtoken::DecodingKey::from_secret(b"super-secret-secret-32-bytes-min");
    jsonwebtoken::decode::<T>(token, &key, &validation)
        .expect("issued token decodes with fixture secret")
        .claims
}

/// Decode the `video` grant of the Muji session-accept's token.
fn accepted_video_grant(events: &[OutboundEvent]) -> DecodedVideoGrant {
    decode_token::<DecodedClaims>(&accepted_token(events)).video
}

fn ctx_with_caps<'a>(
    jid: &'a jid::FullJid,
    caps: Option<waddle_sfu::MediaCapabilities>,
) -> StanzaContext<'a> {
    StanzaContext {
        participant_registration: Some(waddle_sfu::ParticipantRegistrationExpectation::absent()),
        domain: TEST_DOMAIN,
        full_jid: jid,
        occupant_session: Some(test_occupant_session()),
        muc_domain: Some("muc.waddle.test"),
        calls: &waddle_sfu::TenantCallsPolicy::UNRESTRICTED,
        tenant: waddle_xmpp::telemetry::attributes::TenantLabel::UNKNOWN,
        media_capabilities: caps,
    }
}

fn ctx_with_caps_and_session<'a>(
    jid: &'a jid::FullJid,
    caps: Option<waddle_sfu::MediaCapabilities>,
    occupant_session: Option<OccupancySessionGeneration>,
) -> StanzaContext<'a> {
    StanzaContext {
        participant_registration: Some(waddle_sfu::ParticipantRegistrationExpectation::absent()),
        domain: TEST_DOMAIN,
        full_jid: jid,
        occupant_session,
        muc_domain: Some("muc.waddle.test"),
        calls: &waddle_sfu::TenantCallsPolicy::UNRESTRICTED,
        tenant: waddle_xmpp::telemetry::attributes::TenantLabel::UNKNOWN,
        media_capabilities: caps,
    }
}

/// XEP-0045 voice → SFU grant conformance: a voiced occupant's
/// authorization (derived by the websocket-layer Muji gate) mints a
/// token that may publish.
#[test]
fn muji_initiate_with_participant_grants_mints_publishing_token() {
    let iq = muji_session_initiate_iq(
        TEST_INITIATOR,
        &calls_mixer_jid(TEST_DOMAIN).to_string(),
        "room@muc.waddle.test",
        "muji-grants-participant",
    );
    let jid = test_full_jid();
    let handler = JingleHandler::new(fixture_sfu());
    let events = handler.handle(
        &iq,
        &ctx_with_caps(
            &jid,
            Some(waddle_sfu::MediaCapabilities::from_muc_voice(
                waddle_xmpp_core::types::Voice::Voiced,
            )),
        ),
    );

    let grant = accepted_video_grant(&events);
    assert!(grant.can_publish && grant.can_subscribe);
    assert!(!grant.can_publish_data);
}

#[test]
fn muji_initiate_with_context_generation_binds_the_sfu_registration() {
    let iq = muji_session_initiate_iq(
        TEST_INITIATOR,
        &calls_mixer_jid(TEST_DOMAIN).to_string(),
        "room@muc.waddle.test",
        "muji-occupant-session-bound",
    );
    let jid = test_full_jid();
    let call_id = CallId::try_new("room@muc.waddle.test").expect("valid room call id");
    let identity = Identity::from_jid(jid.clone());
    let occupant_session = OccupancySessionGeneration::mint();
    let sfu = Arc::new(
        LiveKitSfu::try_new({
            SfuConfig {
                api_key: ApiKey::new("APIxxxxxxxx"),
                api_secret: ApiSecret::from_text("super-secret-secret-32-bytes-min")
                    .expect("test secret meets min length"),
                webhook_api_key: None,
                webhook_secret: ApiSecret::from_text("super-secret-secret-32-bytes-min")
                    .expect("test secret meets min length"),
                ws_url: WebsocketUrl::try_new("wss://livekit.test/".parse().unwrap()).unwrap(),
                turn_host: TurnHost::new("turn.test"),
                turn_tls_port: 443,
                turn_udp_port: 3478,
                turn_shared_secret: TurnSharedSecret::from_text("turn-secret"),
                token_ttl: Duration::seconds(3600),
                turn_ttl: Duration::seconds(3600),
            }
        })
        .expect("LiveKitSfu init in test"),
    );
    let handler = JingleHandler::new(Arc::clone(&sfu) as Arc<dyn SfuService>);

    let events = handler.handle(
        &iq,
        &ctx_with_caps_and_session(
            &jid,
            Some(waddle_sfu::MediaCapabilities::from_muc_voice(
                waddle_xmpp_core::types::Voice::Voiced,
            )),
            Some(occupant_session),
        ),
    );

    assert!(
        first_error_condition(&events).is_none(),
        "a generation-bound Muji initiate must succeed: {events:?}",
    );
    assert_eq!(
        sfu.participant_occupant_session(&call_id, &identity),
        Some(occupant_session)
    );
}

/// A visitor (occupant without voice) gets a listen-only token: the
/// SFU itself rejects publish attempts regardless of client behaviour.
#[test]
fn muji_initiate_with_visitor_grants_mints_listen_only_token() {
    let iq = muji_session_initiate_iq(
        TEST_INITIATOR,
        &calls_mixer_jid(TEST_DOMAIN).to_string(),
        "room@muc.waddle.test",
        "muji-grants-visitor",
    );
    let jid = test_full_jid();
    let handler = JingleHandler::new(fixture_sfu());
    let events = handler.handle(
        &iq,
        &ctx_with_caps(
            &jid,
            Some(waddle_sfu::MediaCapabilities::from_muc_voice(
                waddle_xmpp_core::types::Voice::Muted,
            )),
        ),
    );

    let grant = accepted_video_grant(&events);
    assert!(grant.can_subscribe, "a visitor may still listen");
    assert!(!grant.can_publish);
    assert!(!grant.can_publish_data);
}

/// Fail closed: a Muji mint reached without gate-derived capabilities
/// must issue NO token at all. A subscribe-only JWT is still a usable
/// credential for the room's media, so an unverified caller must not
/// receive one — the request is refused instead.
#[test]
fn muji_initiate_without_gate_capabilities_is_refused() {
    let iq = muji_session_initiate_iq(
        TEST_INITIATOR,
        &calls_mixer_jid(TEST_DOMAIN).to_string(),
        "room@muc.waddle.test",
        "muji-grants-ungated",
    );
    let jid = test_full_jid();
    let handler = JingleHandler::new(fixture_sfu());
    let events = handler.handle(&iq, &ctx_with_caps(&jid, None));

    assert_eq!(
        first_error_condition(&events),
        Some(DefinedCondition::Forbidden),
        "an ungated Muji join must be forbidden, not granted a listener token: {events:?}",
    );
    assert!(
        session_accept_payload_to(&events, TEST_INITIATOR).is_none(),
        "no session-accept (and therefore no token) may be issued: {events:?}",
    );
}

#[test]
fn muji_initiate_without_context_generation_is_refused_and_does_not_register() {
    let iq = muji_session_initiate_iq(
        TEST_INITIATOR,
        &calls_mixer_jid(TEST_DOMAIN).to_string(),
        "room@muc.waddle.test",
        "muji-occupant-session-missing",
    );
    let jid = test_full_jid();
    let call_id = CallId::try_new("room@muc.waddle.test").expect("valid room call id");
    let identity = Identity::from_jid(jid.clone());
    let sfu = Arc::new(
        LiveKitSfu::try_new({
            SfuConfig {
                api_key: ApiKey::new("APIxxxxxxxx"),
                api_secret: ApiSecret::from_text("super-secret-secret-32-bytes-min")
                    .expect("test secret meets min length"),
                webhook_api_key: None,
                webhook_secret: ApiSecret::from_text("super-secret-secret-32-bytes-min")
                    .expect("test secret meets min length"),
                ws_url: WebsocketUrl::try_new("wss://livekit.test/".parse().unwrap()).unwrap(),
                turn_host: TurnHost::new("turn.test"),
                turn_tls_port: 443,
                turn_udp_port: 3478,
                turn_shared_secret: TurnSharedSecret::from_text("turn-secret"),
                token_ttl: Duration::seconds(3600),
                turn_ttl: Duration::seconds(3600),
            }
        })
        .expect("LiveKitSfu init in test"),
    );
    let handler = JingleHandler::new(Arc::clone(&sfu) as Arc<dyn SfuService>);

    let events = handler.handle(
        &iq,
        &ctx_with_caps_and_session(
            &jid,
            Some(waddle_sfu::MediaCapabilities::from_muc_voice(
                waddle_xmpp_core::types::Voice::Voiced,
            )),
            None,
        ),
    );

    assert_eq!(
        first_error_condition(&events),
        Some(DefinedCondition::InternalServerError),
        "a Muji initiate missing its occupant generation must fail closed: {events:?}",
    );
    assert!(
        session_accept_payload_to(&events, TEST_INITIATOR).is_none(),
        "a failed-closed Muji initiate must not mint a session-accept: {events:?}",
    );
    assert!(
        !sfu.has_call_participant(&call_id, &identity),
        "a failed-closed Muji initiate must not register the participant"
    );
}

// ── #1445: cross-replica routing of Muji signalling ──────────────────

/// The per-JID `session-initiate` rate limit must cover the Muji
/// branch, not just 1:1 Jingle. Before #1445 the Muji branch returned
/// before the limiter ran, so an unlimited stream of Muji initiates
/// could mint JWTs and grow the SFU registry — and since #1445 each
/// one also costs a claim-store lookup and, for a foreign-owned room,
/// a cross-node relay.
#[test]
fn muji_session_initiate_is_rate_limited_per_bare_jid() {
    let jid = test_full_jid();
    let sfu = fixture_sfu();
    let handler = JingleHandler::new(sfu.clone());
    let mixer = calls_mixer_jid(TEST_DOMAIN).to_string();

    // The limiter's default budget is 5 initiates per 30s; the sixth
    // in the same window must be rejected.
    let mut conditions = Vec::new();
    for attempt in 0..7 {
        let iq = muji_session_initiate_iq(
            TEST_INITIATOR,
            &mixer,
            "room@muc.waddle.test",
            &format!("muji-rate-{attempt}"),
        );
        let mut context = ctx(&jid);
        context.participant_registration = sfu.participant_registration_expectation(
            &CallId::try_new("room@muc.waddle.test").expect("call"),
            &Identity::from_jid(jid.clone()),
        );
        let events = handler.handle(&iq, &context);
        conditions.push(first_error_condition(&events));
    }

    assert!(
        conditions.contains(&Some(DefinedCondition::PolicyViolation)),
        "a sustained Muji session-initiate burst must hit the rate limit: {conditions:?}",
    );
    assert!(
        conditions[0].is_none(),
        "the first initiate in the window must still succeed: {:?}",
        conditions[0],
    );
}

// ── Session-terminate sid binding (#1608) ─────────────────────────────

#[tokio::test]
async fn muji_session_terminate_with_stale_sid_does_not_tear_down_current_session() {
    // The #1608 race: a late-flushed terminate for an OLD call (old
    // Jingle sid) arrives after the user rejoined the same room with
    // a NEW session. The room-scoped teardown used to end the new
    // call; the sid binding recorded at session-initiate must reject
    // the stale terminate instead.
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = fixture_sfu_with_admin(Arc::clone(&admin));
    let room_jid_str = "room@muc.waddle.test";
    let call_id = CallId::try_new(room_jid_str).expect("valid call id");
    let jid = test_full_jid();

    // Join with the CURRENT session's sid via the real initiate path
    // so the binding is recorded exactly where production records it.
    let initiate = muji_session_initiate_iq(
        TEST_INITIATOR,
        &calls_mixer_jid(TEST_DOMAIN).to_string(),
        room_jid_str,
        "muji-current",
    );
    let handler = JingleHandler::new(Arc::clone(&sfu));
    let events = handler.handle(&initiate, &ctx(&jid));
    assert!(
        first_error_condition(&events).is_none(),
        "fixture initiate must succeed: {events:?}",
    );

    let stale_terminate = muji_session_terminate_iq(
        TEST_INITIATOR,
        &calls_mixer_jid(TEST_DOMAIN).to_string(),
        room_jid_str,
        "muji-stale",
    );
    let events = handler.handle(&stale_terminate, &ctx(&jid));
    drain_spawned_admin_tasks().await;

    assert_eq!(
        first_error_condition(&events),
        Some(DefinedCondition::ItemNotFound),
        "stale-sid Muji terminate must get item-not-found/unknown-session: {events:?}",
    );
    assert!(
        first_error_application_condition(&events).is_some_and(|condition| {
            condition.name() == "unknown-session"
                && condition.ns() == waddle_xmpp::xep::xep0166::NS_JINGLE_ERRORS
        }),
        "stale-sid Muji terminate must carry the XEP-0166 unknown-session condition",
    );
    assert!(
        sfu.has_call_participant(&call_id, &waddle_sfu::Identity::from_jid(jid.clone())),
        "stale-sid terminate must not unregister the current session's participant",
    );
    assert!(
        admin.remove_snapshot().is_empty(),
        "stale-sid terminate must not schedule RemoveParticipant",
    );
    assert!(
        admin.delete_snapshot().is_empty(),
        "stale-sid terminate must not schedule DeleteRoom",
    );
}

#[tokio::test]
async fn muji_session_terminate_with_matching_sid_tears_down_as_today() {
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = fixture_sfu_with_admin(Arc::clone(&admin));
    let room_jid_str = "room@muc.waddle.test";
    let call_id = CallId::try_new(room_jid_str).expect("valid call id");
    let jid = test_full_jid();

    let initiate = muji_session_initiate_iq(
        TEST_INITIATOR,
        &calls_mixer_jid(TEST_DOMAIN).to_string(),
        room_jid_str,
        "muji-current",
    );
    let handler = JingleHandler::new(Arc::clone(&sfu));
    let events = handler.handle(&initiate, &ctx(&jid));
    assert!(
        first_error_condition(&events).is_none(),
        "fixture initiate must succeed: {events:?}",
    );

    let terminate = muji_session_terminate_iq(
        TEST_INITIATOR,
        &calls_mixer_jid(TEST_DOMAIN).to_string(),
        room_jid_str,
        "muji-current",
    );
    let events = handler.handle(&terminate, &ctx(&jid));
    drain_spawned_admin_tasks().await;

    assert!(
        first_error_condition(&events).is_none(),
        "matching-sid Muji terminate must succeed: {events:?}",
    );
    assert!(
        !sfu.has_call_participant(&call_id, &waddle_sfu::Identity::from_jid(jid.clone())),
        "matching-sid terminate must unregister the participant",
    );
    assert_eq!(admin.remove_snapshot().len(), 1);
}

#[tokio::test]
async fn same_sid_terminate_is_fenced_by_the_occupant_generation() {
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = fixture_sfu_with_admin(Arc::clone(&admin));
    let room_jid_str = "room@muc.waddle.test";
    let call_id = CallId::try_new(room_jid_str).expect("valid call id");
    let jid = test_full_jid();
    let displaced = OccupancySessionGeneration::mint();
    let replacement = OccupancySessionGeneration::mint();
    let media_capabilities = Some(waddle_sfu::MediaCapabilities::from_muc_voice(
        waddle_xmpp_core::types::Voice::Voiced,
    ));
    let handler = JingleHandler::new(Arc::clone(&sfu));
    let initiate = muji_session_initiate_iq(
        TEST_INITIATOR,
        &calls_mixer_jid(TEST_DOMAIN).to_string(),
        room_jid_str,
        "muji-reused",
    );
    let events = handler.handle(
        &initiate,
        &ctx_with_caps_and_session(&jid, media_capabilities, Some(replacement)),
    );
    assert!(
        first_error_condition(&events).is_none(),
        "replacement initiate must succeed: {events:?}",
    );

    let terminate = muji_session_terminate_iq(
        TEST_INITIATOR,
        &calls_mixer_jid(TEST_DOMAIN).to_string(),
        room_jid_str,
        "muji-reused",
    );
    let stale_events = handler.handle(
        &terminate,
        &ctx_with_caps_and_session(&jid, media_capabilities, Some(displaced)),
    );
    assert_eq!(
        first_error_condition(&stale_events),
        Some(DefinedCondition::ItemNotFound),
        "a stale generation must not be authorized by reusing the current SID",
    );
    assert!(
        sfu.has_call_participant(&call_id, &Identity::from_jid(jid.clone())),
        "the replacement registration must survive the stale terminate",
    );

    let matching_events = handler.handle(
        &terminate,
        &ctx_with_caps_and_session(&jid, media_capabilities, Some(replacement)),
    );
    drain_spawned_admin_tasks().await;
    assert!(
        first_error_condition(&matching_events).is_none(),
        "the matching generation must still terminate successfully: {matching_events:?}",
    );
    assert!(
        !sfu.has_call_participant(&call_id, &Identity::from_jid(jid)),
        "the matching generation must remove its registration",
    );
    assert_eq!(admin.remove_snapshot().len(), 1);
}

#[test]
fn empty_muji_session_initiate_preserves_registration_and_issues_no_token() {
    // XEP-0166 §7.2 requires at least one content definition. The
    // Muji room marker cannot replace it or authorize SFU mutations.
    for has_incumbent in [false, true] {
        let sfu = fixture_livekit_sfu();
        let jid = test_full_jid();
        let identity = Identity::from_jid(jid.clone());
        let room = "room@muc.waddle.test";
        let call = CallId::try_new(room).expect("room call");
        let incumbent = OccupancySessionGeneration::mint();
        let incumbent_sid = waddle_sfu::SessionBinding::try_new("incumbent").expect("session");
        let incumbent_token = has_incumbent.then(|| {
            sfu.issue_join_token_with_session(
                &MintGrant::unchecked(&call, &identity),
                waddle_sfu::MediaCapabilities::direct_call_peer(),
                SessionPublication {
                    session: &incumbent_sid,
                    occupant: incumbent,
                    expected: waddle_sfu::ParticipantRegistrationExpectation::absent(),
                },
            )
            .expect("incumbent token")
            .expect("incumbent registration")
        });
        let issued_before = sfu.issued_count(&call, &identity);
        let mut context = ctx(&jid);
        context.occupant_session = Some(OccupancySessionGeneration::mint());
        context.participant_registration =
            sfu.participant_registration_expectation(&call, &identity);
        let mut jingle = Jingle::new(Action::SessionInitiate, SessionId("empty".into()));
        jingle.initiator = Some(jid.clone().into());
        let mut payload: Element = jingle.into();
        payload.append_child(Muji::for_room(room.parse().expect("room JID")).to_element());
        let iq = Iq::Set {
            from: Some(jid.clone().into()),
            to: Some(calls_mixer_jid(TEST_DOMAIN).into()),
            id: "empty-muji".into(),
            payload,
        };

        let events = JingleHandler::new(sfu.clone()).handle(&iq, &context);

        assert_eq!(
            first_error_condition(&events),
            Some(DefinedCondition::BadRequest),
            "empty initiate must be rejected: {events:?}",
        );
        assert!(!has_session_accept_to(&events, TEST_INITIATOR));
        assert_eq!(sfu.issued_count(&call, &identity), issued_before);
        assert_eq!(sfu.has_call_participant(&call, &identity), has_incumbent);
        assert_eq!(
            sfu.participant_occupant_session(&call, &identity),
            has_incumbent.then_some(incumbent),
        );
        assert_eq!(
            sfu.participant_session_binding(&call, &identity),
            has_incumbent.then_some(incumbent_sid),
        );
        if let Some(token) = incumbent_token {
            assert!(!sfu.is_revoked(&token.jti));
        }
    }
}

#[test]
fn muji_session_initiate_with_unbindable_sid_is_rejected_before_registering() {
    // Codex review P2 on #1626: an accepted initiate whose sid cannot
    // be bound (over the 256-byte SessionBinding cap — xmpp_parsers
    // puts no limit on Jingle sids) would leave the registration
    // unbound and thus unprotected by the #1608 stale-terminate gate.
    // Reject the initiate outright instead: no token, no registration.
    let sfu = fixture_sfu();
    let room_jid_str = "room@muc.waddle.test";
    let call_id = CallId::try_new(room_jid_str).expect("valid call id");
    let jid = test_full_jid();
    let oversized_sid = "s".repeat(300);

    let initiate = muji_session_initiate_iq(
        TEST_INITIATOR,
        &calls_mixer_jid(TEST_DOMAIN).to_string(),
        room_jid_str,
        &oversized_sid,
    );
    let handler = JingleHandler::new(Arc::clone(&sfu));
    let events = handler.handle(&initiate, &ctx(&jid));

    assert_eq!(
        first_error_condition(&events),
        Some(DefinedCondition::BadRequest),
        "unbindable-sid Muji initiate must be rejected with bad-request: {events:?}",
    );
    assert!(
        !sfu.has_call_participant(&call_id, &waddle_sfu::Identity::from_jid(jid.clone())),
        "rejected initiate must not register the participant",
    );
    assert!(
        !has_session_accept_to(&events, TEST_INITIATOR),
        "rejected initiate must not mint a session-accept",
    );
}

#[test]
fn replacement_muji_initiate_retires_only_the_displaced_generations_token() {
    let sfu = fixture_livekit_sfu();
    let jid = test_full_jid();
    let identity = Identity::from_jid(jid.clone());
    let call = CallId::try_new("room@muc.waddle.test").expect("room call");
    let displaced = OccupancySessionGeneration::mint();
    let old_token = sfu
        .issue_join_token_with_session(
            &MintGrant::unchecked(&call, &identity),
            waddle_sfu::MediaCapabilities::direct_call_peer(),
            SessionPublication {
                session: &waddle_sfu::SessionBinding::try_new("displaced").expect("session"),
                occupant: displaced,
                expected: sfu
                    .participant_registration_expectation(&call, &identity)
                    .expect("expectation"),
            },
        )
        .expect("old mint")
        .expect("old publication");
    let successor = OccupancySessionGeneration::mint();
    let mut context = ctx_with_caps_and_session(
        &jid,
        Some(waddle_sfu::MediaCapabilities::direct_call_peer()),
        Some(successor),
    );
    context.participant_registration = sfu.participant_registration_expectation(&call, &identity);
    let iq = muji_session_initiate_iq(
        TEST_INITIATOR,
        &calls_mixer_jid(TEST_DOMAIN).to_string(),
        call.as_str(),
        "successor",
    );
    let events = JingleHandler::new(sfu.clone()).handle(&iq, &context);
    assert!(first_error_condition(&events).is_none(), "{events:?}");
    let accept = session_accept_payload_to(&events, TEST_INITIATOR).expect("session accept");
    let jingle = Jingle::try_from(accept.clone()).expect("Jingle accept");
    let Some(Transport::Unknown(transport)) = &jingle.contents[0].transport else {
        panic!("expected LiveKit transport");
    };
    let WaddleLiveKitTransport::Issued(issued) =
        WaddleLiveKitTransport::try_from(transport).expect("transport")
    else {
        panic!("expected issued credentials");
    };
    let new_jti = issued.token.unverified_jti().expect("issued JTI");
    assert!(sfu.is_revoked(&old_token.jti));
    assert!(!sfu.is_revoked(&new_jti));
    assert_eq!(
        sfu.participant_occupant_session(&call, &identity),
        Some(successor)
    );
    assert_eq!(sfu.issued_count(&call, &identity), 1);
}

#[test]
fn stale_authorization_cannot_overwrite_the_replacement_muji_registration() {
    let sfu = fixture_sfu();
    let room = "room@muc.waddle.test";
    let call = CallId::try_new(room).expect("room call");
    let jid = test_full_jid();
    let identity = waddle_sfu::Identity::from_jid(jid.clone());
    let first = OccupancySessionGeneration::mint();
    let second = OccupancySessionGeneration::mint();
    let mut old_context = ctx(&jid);
    old_context.occupant_session = Some(first);
    old_context.participant_registration =
        sfu.participant_registration_expectation(&call, &identity);
    let replacement_sid = waddle_sfu::SessionBinding::try_new("replacement").expect("session");
    let replacement_token = sfu
        .issue_join_token_with_session(
            &MintGrant::unchecked(&call, &identity),
            waddle_sfu::MediaCapabilities::direct_call_peer(),
            SessionPublication {
                session: &replacement_sid,
                occupant: second,
                expected: old_context
                    .participant_registration
                    .expect("captured expectation"),
            },
        )
        .expect("replacement mint")
        .expect("replacement registration");
    let handler = JingleHandler::new(sfu.clone());
    let iq = muji_session_initiate_iq(
        TEST_INITIATOR,
        &calls_mixer_jid(TEST_DOMAIN).to_string(),
        room,
        "displaced",
    );
    let events = handler.handle(&iq, &old_context);
    assert_eq!(
        first_error_condition(&events),
        Some(DefinedCondition::Forbidden)
    );
    assert!(!has_session_accept_to(&events, TEST_INITIATOR));
    assert_eq!(
        sfu.participant_occupant_session(&call, &identity),
        Some(second)
    );
    assert_eq!(
        sfu.participant_session_binding(&call, &identity),
        Some(replacement_sid)
    );
    assert!(!sfu.is_revoked(&replacement_token.jti));
}

#[test]
fn muji_initiate_without_registration_expectation_fails_closed() {
    let sfu = fixture_sfu();
    let jid = test_full_jid();
    let call = CallId::try_new("room@muc.waddle.test").expect("call");
    let identity = Identity::from_jid(jid.clone());
    let mut context = ctx(&jid);
    context.participant_registration = None;
    let iq = muji_session_initiate_iq(
        TEST_INITIATOR,
        &calls_mixer_jid(TEST_DOMAIN).to_string(),
        call.as_str(),
        "missing-expectation",
    );
    let events = JingleHandler::new(sfu.clone()).handle(&iq, &context);
    assert_eq!(
        first_error_condition(&events),
        Some(DefinedCondition::InternalServerError)
    );
    assert!(!sfu.has_call_participant(&call, &identity));
    assert!(!has_session_accept_to(&events, TEST_INITIATOR));
}

// ── Mixer follow-up actions (XEP-0166 §6.6, §6.7, §7.2) ───────────────────

const ROOM: &str = "room@muc.waddle.test";

fn mixer_str() -> String {
    calls_mixer_jid(TEST_DOMAIN).to_string()
}

/// A follow-up Jingle IQ to the mixer with NO `<muji/>` child, as a
/// standards-following peer sends it (XEP-0272 puts `<muji/>` only on
/// the session-initiate).
fn plain_jingle_iq(action: Action, sid: &str, children: Vec<Element>) -> Iq {
    let jingle = Jingle::new(action, SessionId(sid.into()));
    let mut elem: Element = jingle.into();
    for child in children {
        elem.append_child(child);
    }
    Iq::Set {
        from: Some(TEST_INITIATOR.parse().unwrap()),
        to: Some(mixer_str().parse().unwrap()),
        id: format!("plain-{sid}"),
        payload: elem,
    }
}

fn joined_handler(sid: &str) -> (JingleHandler, Arc<dyn SfuService>, jid::FullJid) {
    let sfu = fixture_sfu();
    let handler = JingleHandler::new(Arc::clone(&sfu));
    let jid = test_full_jid();
    let initiate = muji_session_initiate_iq(TEST_INITIATOR, &mixer_str(), ROOM, sid);
    let events = handler.handle(&initiate, &ctx(&jid));
    assert!(has_session_accept_to(&events, TEST_INITIATOR), "{events:?}");
    (handler, sfu, jid)
}

fn is_registered(sfu: &Arc<dyn SfuService>, jid: &jid::FullJid) -> bool {
    sfu.has_call_participant(
        &CallId::try_new(ROOM).expect("room call id"),
        &Identity::from_jid(jid.clone()),
    )
}

fn only_result_ack(events: &[OutboundEvent]) -> bool {
    matches!(
        events,
        [OutboundEvent::SendStanza(stanza)]
            if matches!(stanza.as_ref(), Stanza::Iq(iq) if matches!(iq.as_ref(), Iq::Result { payload: None, .. }))
    )
}

#[test]
fn plain_session_terminate_to_mixer_is_acked_and_unregisters() {
    // XEP-0166 §6.7: "Upon receiving session-terminate message, the
    // other party MUST then acknowledge termination of the session".
    // The terminate carries no `<muji/>`.
    let (handler, sfu, jid) = joined_handler("plain-term");
    assert!(is_registered(&sfu, &jid));
    let events = handler.handle(
        &plain_jingle_iq(Action::SessionTerminate, "plain-term", vec![]),
        &ctx(&jid),
    );
    assert!(
        only_result_ack(&events),
        "expected one result ack: {events:?}"
    );
    assert!(!is_registered(&sfu, &jid), "terminate must unregister");

    // The session is gone: a repeat is unknown-session.
    let again = handler.handle(
        &plain_jingle_iq(Action::SessionTerminate, "plain-term", vec![]),
        &ctx(&jid),
    );
    assert_eq!(
        first_error_condition(&again),
        Some(DefinedCondition::ItemNotFound)
    );
    assert_eq!(
        first_error_application_condition(&again).map(|e| e.name()),
        Some("unknown-session")
    );
}

#[test]
fn plain_follow_up_with_unknown_sid_is_unknown_session() {
    let (handler, sfu, jid) = joined_handler("known-sid");
    for action in [Action::SessionTerminate, Action::SessionInfo] {
        let events = handler.handle(&plain_jingle_iq(action, "other-sid", vec![]), &ctx(&jid));
        assert_eq!(
            first_error_condition(&events),
            Some(DefinedCondition::ItemNotFound)
        );
        assert_eq!(
            first_error_application_condition(&events).map(|e| e.name()),
            Some("unknown-session")
        );
    }
    assert!(is_registered(&sfu, &jid), "unknown sid must not tear down");
}

#[test]
fn plain_terminate_from_another_resource_cannot_end_the_session() {
    let (handler, sfu, jid) = joined_handler("owned-sid");
    let other: jid::FullJid = "alice@waddle.test/mobile".parse().unwrap();
    let events = handler.handle(
        &plain_jingle_iq(Action::SessionTerminate, "owned-sid", vec![]),
        &ctx(&other),
    );
    assert_eq!(
        first_error_condition(&events),
        Some(DefinedCondition::ItemNotFound)
    );
    assert!(is_registered(&sfu, &jid));
}

#[test]
fn empty_session_info_ping_to_mixer_is_acked() {
    // XEP-0166 §6.6: "If either party receives an empty session-info
    // message for an active session, it MUST send an empty IQ result".
    let (handler, _sfu, jid) = joined_handler("ping-sid");
    let events = handler.handle(
        &plain_jingle_iq(Action::SessionInfo, "ping-sid", vec![]),
        &ctx(&jid),
    );
    assert!(
        only_result_ack(&events),
        "expected one result ack: {events:?}"
    );
}

#[test]
fn session_info_with_unknown_payload_is_unsupported_info() {
    // XEP-0166 §6.6: an informational payload the recipient does not
    // understand gets <feature-not-implemented/> + <unsupported-info/>.
    let (handler, _sfu, jid) = joined_handler("info-sid");
    let ringing: Element = "<ringing xmlns='urn:xmpp:jingle:apps:rtp:info:1'/>"
        .parse()
        .unwrap();
    let events = handler.handle(
        &plain_jingle_iq(Action::SessionInfo, "info-sid", vec![ringing]),
        &ctx(&jid),
    );
    assert_eq!(
        first_error_condition(&events),
        Some(DefinedCondition::FeatureNotImplemented)
    );
    let app = first_error_application_condition(&events).expect("jingle error condition");
    assert_eq!(app.name(), "unsupported-info");
    assert_eq!(app.ns(), "urn:xmpp:jingle:errors:1");
}

#[test]
fn content_add_to_mixer_is_acked_then_rejected() {
    // XEP-0166 §7.2: the recipient of a content-add "MUST send a
    // content-accept ... if not, it MUST send a content-reject".
    let (handler, sfu, jid) = joined_handler("add-sid");
    let content: Element = "<content xmlns='urn:xmpp:jingle:1' creator='initiator' name='video'>\
        <description xmlns='urn:xmpp:jingle:apps:rtp:1' media='video'/></content>"
        .parse()
        .unwrap();
    let events = handler.handle(
        &plain_jingle_iq(Action::ContentAdd, "add-sid", vec![content]),
        &ctx(&jid),
    );
    assert_eq!(events.len(), 2, "{events:?}");
    let OutboundEvent::SendStanza(first) = &events[0] else {
        panic!("{events:?}")
    };
    assert!(matches!(first.as_ref(), Stanza::Iq(iq) if matches!(iq.as_ref(), Iq::Result { .. })));
    let OutboundEvent::SendStanza(second) = &events[1] else {
        panic!("{events:?}")
    };
    let Stanza::Iq(iq) = second.as_ref() else {
        panic!("{events:?}")
    };
    let Iq::Set {
        payload, from, to, ..
    } = iq.as_ref()
    else {
        panic!("{events:?}")
    };
    assert_eq!(from.as_ref().map(|j| j.to_string()), Some(mixer_str()));
    assert_eq!(
        to.as_ref().map(|j| j.to_string()),
        Some(TEST_INITIATOR.into())
    );
    assert_eq!(payload.attr("action"), Some("content-reject"));
    assert_eq!(payload.attr("sid"), Some("add-sid"));
    let rejected: Vec<_> = payload
        .children()
        .filter(|c| c.name() == "content")
        .collect();
    assert_eq!(rejected.len(), 1);
    assert_eq!(rejected[0].attr("name"), Some("video"));
    assert!(
        is_registered(&sfu, &jid),
        "content-reject keeps the session"
    );
}

#[test]
fn muji_initiate_without_session_disposition_is_bad_request_and_mints_nothing() {
    // XEP-0166 §7.2: "if this rule is violated, the responder MUST
    // return a <bad-request/> error" (at least one content MUST have
    // disposition "session").
    let sfu = fixture_sfu();
    let jid = test_full_jid();
    let iq = muji_session_initiate_iq(TEST_INITIATOR, &mixer_str(), ROOM, "early-only");
    let Iq::Set {
        from,
        to,
        id,
        payload,
    } = iq
    else {
        unreachable!()
    };
    let mut jingle = Jingle::try_from(payload).expect("initiate parses");
    for content in &mut jingle.contents {
        content.disposition = xmpp_parsers::jingle::Disposition::EarlySession;
    }
    // The `<muji/>` child rides along in `Jingle::other`.
    let payload: Element = jingle.into();
    assert!(find_muji(&payload).is_some());
    let iq = Iq::Set {
        from,
        to,
        id,
        payload,
    };
    let handler = JingleHandler::new(Arc::clone(&sfu));
    let events = handler.handle(&iq, &ctx(&jid));
    assert_eq!(
        first_error_condition(&events),
        Some(DefinedCondition::BadRequest)
    );
    assert!(!has_session_accept_to(&events, TEST_INITIATOR));
    assert!(!is_registered(&sfu, &jid), "no registration or token");
}

// ── Per-tenant calls policy (`calls` in the tenant manifest) ───────

fn first_error(events: &[OutboundEvent]) -> Option<(ErrorType, DefinedCondition)> {
    events.iter().find_map(|ev| {
        let OutboundEvent::SendStanza(stanza) = ev else {
            return None;
        };
        let Stanza::Iq(reply) = stanza.as_ref() else {
            return None;
        };
        let Iq::Error { error, .. } = reply.as_ref() else {
            return None;
        };
        Some((error.type_.clone(), error.defined_condition.clone()))
    })
}

fn muji_join_under(
    handler: &JingleHandler,
    policy: &waddle_sfu::TenantCallsPolicy,
    initiator: &str,
    room: &str,
) -> Vec<OutboundEvent> {
    let iq = muji_session_initiate_iq(
        initiator,
        &calls_mixer_jid(TEST_DOMAIN).to_string(),
        room,
        "tenant-calls",
    );
    let jid: jid::FullJid = initiator.parse().unwrap();
    handler.handle(
        &iq,
        &StanzaContext {
            calls: policy,
            tenant: waddle_xmpp::telemetry::attributes::TenantLabel::UNKNOWN,
            ..ctx(&jid)
        },
    )
}

#[test]
fn tenant_with_calls_disabled_gets_service_unavailable_and_no_token() {
    let sfu = fixture_livekit_sfu();
    let handler = JingleHandler::new(sfu.clone());
    let policy = waddle_sfu::TenantCallsPolicy {
        enabled: false,
        ..waddle_sfu::TenantCallsPolicy::UNRESTRICTED
    };
    let events = muji_join_under(&handler, &policy, TEST_INITIATOR, "room@muc.waddle.test");

    assert_eq!(
        first_error(&events),
        Some((ErrorType::Cancel, DefinedCondition::ServiceUnavailable)),
        "{events:?}"
    );
    assert!(session_accept_payload_to(&events, TEST_INITIATOR).is_none());
    assert!(sfu.active_calls().is_empty(), "nothing may be registered");
}

#[test]
fn tenant_at_its_room_limit_gets_resource_constraint_for_a_new_room_only() {
    let handler = JingleHandler::new(fixture_livekit_sfu());
    let policy = waddle_sfu::TenantCallsPolicy {
        max_concurrent_rooms: Some(1),
        ..waddle_sfu::TenantCallsPolicy::UNRESTRICTED
    };
    let first = muji_join_under(&handler, &policy, TEST_INITIATOR, "one@muc.waddle.test");
    assert!(session_accept_payload_to(&first, TEST_INITIATOR).is_some());

    // A second occupant joins the room already in use: not a new room.
    let bob = "bob@waddle.test/phone";
    let same_room = muji_join_under(&handler, &policy, bob, "one@muc.waddle.test");
    assert_eq!(first_error(&same_room), None, "{same_room:?}");

    let other_room = muji_join_under(&handler, &policy, TEST_INITIATOR, "two@muc.waddle.test");
    assert_eq!(
        first_error(&other_room),
        Some((ErrorType::Wait, DefinedCondition::ResourceConstraint)),
        "{other_room:?}"
    );
}

#[test]
fn tenant_at_its_participant_limit_gets_resource_constraint() {
    let handler = JingleHandler::new(fixture_livekit_sfu());
    let policy = waddle_sfu::TenantCallsPolicy {
        max_participants_per_room: Some(2),
        ..waddle_sfu::TenantCallsPolicy::UNRESTRICTED
    };
    let room = "full@muc.waddle.test";
    for member in [TEST_INITIATOR, "bob@waddle.test/phone"] {
        let events = muji_join_under(&handler, &policy, member, room);
        assert_eq!(first_error(&events), None, "{member}: {events:?}");
    }
    let third = muji_join_under(&handler, &policy, "carol@waddle.test/web", room);
    assert_eq!(
        first_error(&third),
        Some((ErrorType::Wait, DefinedCondition::ResourceConstraint)),
        "{third:?}"
    );
}

/// Call-setup counters carry the bounded `tenant` label: a served tenant's id,
/// never a JID, room or call id.
#[tokio::test(flavor = "current_thread")]
async fn call_setup_counters_are_labelled_with_the_bounded_tenant() {
    use waddle_xmpp::telemetry::attributes::{set_served_tenants, TenantLabel};

    let metrics = waddle_xmpp::telemetry::test_support::acquire().await;
    let tenant_id = waddle_broker_core::identity::TenantId::parse(TEST_DOMAIN).expect("tenant id");
    set_served_tenants([&tenant_id]);
    let label = TenantLabel::of(&tenant_id);
    assert_eq!(label.as_str(), TEST_DOMAIN);

    let handler = JingleHandler::new(fixture_livekit_sfu());
    let join = |policy: &waddle_sfu::TenantCallsPolicy, room: &str| {
        let iq = muji_session_initiate_iq(
            TEST_INITIATOR,
            &calls_mixer_jid(TEST_DOMAIN).to_string(),
            room,
            "tenant-metrics",
        );
        let jid: jid::FullJid = TEST_INITIATOR.parse().unwrap();
        handler.handle(
            &iq,
            &StanzaContext {
                calls: policy,
                tenant: label,
                ..ctx(&jid)
            },
        )
    };
    let disabled = waddle_sfu::TenantCallsPolicy {
        enabled: false,
        ..waddle_sfu::TenantCallsPolicy::UNRESTRICTED
    };
    let one_room = waddle_sfu::TenantCallsPolicy {
        max_concurrent_rooms: Some(1),
        ..waddle_sfu::TenantCallsPolicy::UNRESTRICTED
    };
    join(&disabled, "off@muc.waddle.test");
    join(&one_room, "one@muc.waddle.test");
    join(&one_room, "two@muc.waddle.test");

    let sum =
        |name: &str, required: &[(&str, &str)]| metrics.counter_sum(name, required).unwrap_or(0);
    let tenant = ("tenant", TEST_DOMAIN);
    assert_eq!(sum("waddle.call.setup.attempted", &[tenant]), 3);
    assert_eq!(sum("waddle.call.setup.ok", &[tenant]), 1);
    assert_eq!(
        sum(
            "waddle.call.setup.failed",
            &[("reason", "calls_disabled"), tenant]
        ),
        1
    );
    assert_eq!(
        sum(
            "waddle.call.setup.failed",
            &[("reason", "calls_quota_exceeded"), tenant]
        ),
        1
    );
    // Only the tenant domain appears as a label value; no JID, room or call id.
    for name in [
        "waddle.call.setup.attempted",
        "waddle.call.setup.ok",
        "waddle.call.setup.failed",
    ] {
        for (_, attributes) in metrics.counter_samples(name).unwrap_or_default() {
            for (key, value) in attributes {
                assert!(
                    !value.contains('@') && !value.contains("muc."),
                    "{name} label {key}={value} leaks a JID or room"
                );
            }
        }
    }
}

#[derive(serde::Deserialize)]
struct DecodedLifetime {
    iat: i64,
    exp: i64,
}

#[test]
fn tenant_token_ttl_shortens_the_token_and_never_exceeds_the_sfu_lifetime() {
    // The fixture SFU's own lifetime is 3600 seconds.
    let lifetime_under = |token_ttl: Option<Duration>| {
        let handler = JingleHandler::new(fixture_livekit_sfu());
        let policy = waddle_sfu::TenantCallsPolicy {
            token_ttl,
            ..waddle_sfu::TenantCallsPolicy::UNRESTRICTED
        };
        let events = muji_join_under(&handler, &policy, TEST_INITIATOR, "ttl@muc.waddle.test");
        let claims: DecodedLifetime = decode_token(&accepted_token(&events));
        claims.exp - claims.iat
    };

    assert_eq!(lifetime_under(None), 3600);
    assert_eq!(lifetime_under(Some(Duration::seconds(90))), 90);
    assert_eq!(lifetime_under(Some(Duration::seconds(7200))), 3600);
}

#[test]
fn a_room_of_another_tenant_is_never_minted_a_token() {
    let handler = JingleHandler::new(fixture_livekit_sfu());
    let jid = test_full_jid();
    // The connection is served by tenant `waddle.test`; the room is on the
    // MUC service of another tenant.
    let iq = muji_session_initiate_iq(
        TEST_INITIATOR,
        &calls_mixer_jid(TEST_DOMAIN).to_string(),
        "room@muc.other-tenant.test",
        "foreign-room",
    );
    let events = handler.handle(&iq, &ctx(&jid));
    assert!(first_error(&events).is_some(), "{events:?}");
    assert!(session_accept_payload_to(&events, TEST_INITIATOR).is_none());
}

/// A room that holds each marker until its sender is in the call.
mod held_markers {
    use super::audio_video_muji;
    use jid::FullJid;
    use waddle_xmpp::muc::{MucRoom, RoomConfig};
    use xmpp_parsers::presence::Presence;

    fn room() -> MucRoom {
        MucRoom::new(
            "room@conf.example".parse().expect("room"),
            "wad-1".into(),
            "chan-1".into(),
            RoomConfig::default(),
        )
    }

    fn session(nick: &str) -> FullJid {
        format!("{nick}@example.com/web").parse().expect("session")
    }

    fn hold(room: &mut MucRoom, nick: &str) {
        let stanza = Box::new(Presence::available());
        let held = room.hold_call_marker(nick, session(nick), audio_video_muji(), stanza);
        assert!(!held.active_call_started);
    }

    /// Whether the marker shown is the room's only one, and whether it
    /// continues the call the room was shown before.
    fn show(room: &mut MucRoom, nick: &str) -> (bool, bool) {
        let (state, _) = room
            .show_held_marker(nick, &session(nick))
            .expect("held marker");
        (state.active_call_started, state.continues_call)
    }

    #[test]
    fn a_call_goes_on_while_a_held_marker_outlasts_the_shown_ones() {
        let mut room = room();
        hold(&mut room, "alice");
        assert_eq!(show(&mut room, "alice"), (true, false));
        hold(&mut room, "bob");
        room.clear_muji_presence("alice", &session("alice"));
        assert_eq!(show(&mut room, "bob"), (true, true));
    }

    #[test]
    fn a_call_that_ran_out_of_markers_is_not_continued() {
        let mut room = room();
        hold(&mut room, "alice");
        show(&mut room, "alice");
        room.clear_muji_presence("alice", &session("alice"));
        hold(&mut room, "bob");
        assert_eq!(show(&mut room, "bob"), (true, false));
    }

    #[test]
    fn two_first_callers_start_one_call() {
        let mut room = room();
        hold(&mut room, "alice");
        hold(&mut room, "bob");
        assert_eq!(show(&mut room, "bob"), (true, false));
        assert_eq!(show(&mut room, "alice"), (false, true));
    }
}
