//! Public Phase B/C wire regressions; real planner coverage lives in muc_occupant_progress_tests.
use super::detached_progress_support as detached;
use super::ingress_support::IngressFixture;
use jid::{BareJid, FullJid};
use kameo::actor::Spawn;
use std::sync::Arc;
use std::time::Duration;
use waddle_server::ingress::commit::commit_submission;
use waddle_server::ingress::effects::delivery::ExternalDeliveryEffect;
use waddle_server::ingress::effects::Effect;
use waddle_server::ingress::{
    EffectReceiptKey, ExternalEffect, IngressDecision, IngressSubmission, PlanSuppressionPolicy,
    PlannedEffect, RecoveryEnvironment,
};
use waddle_xmpp::ingress::{
    DigestContext, DigestInput, EffectMessageIdentity, EntityGeneration, IngressEffectIntent,
    NormalizedTarget, StoredMessagePayload,
};
use waddle_xmpp::muc::room_actor::Join;
use waddle_xmpp::muc::room_registry_actor::{CreateRoom, RoomRegistryActor};
use waddle_xmpp::registry::ConnectionRegistry;
use waddle_xmpp::stream_management::InMemorySmSessionRegistry;
use waddle_xmpp::xep::xep0421::{self, OccupantId, OccupantIdSecret};
use waddle_xmpp::{Affiliation, Role, Stanza};
use waddle_xmpp_core::xep0359::{add_stanza_id, extract_stanza_ids, StanzaId};
use xmpp_parsers::message::{Message, MessageType};

fn room() -> BareJid {
    "room@muc.example.com".parse().expect("room")
}
fn stamp() -> StanzaId {
    StanzaId::new("frozen-room-id", room().into())
}
fn occupant_id() -> waddle_xmpp::xep::xep0421::OccupantId {
    waddle_xmpp::xep::xep0421::OccupantId("opaque-occupant".into())
}

fn make_submission(fixture: &IngressFixture, system: bool) -> IngressSubmission {
    let mut submission = fixture.submission(Some("muc-wire-retry"), "frozen content");
    submission.target = NormalizedTarget::Bare(room());
    submission.plan.sanitized_message.type_ = MessageType::Groupchat;
    submission.plan.sanitized_message.to = Some(room().into());
    refresh_digest(&mut submission);
    let mut source = submission.plan.sanitized_message.clone();
    source.from = Some(if system {
        room().into()
    } else {
        room()
            .with_resource_str("original-nick")
            .expect("nick")
            .into()
    });
    add_stanza_id(&mut source, &stamp());
    if !system {
        waddle_xmpp::xep::xep0421::set_occupant_id_on_message(&mut source, &occupant_id());
    }
    let [a, b, _] = detached::resources();
    let occupants = vec![a, b, submission.sender.clone()];
    let identity = EffectMessageIdentity::StanzaId(stamp());
    submission.plan.intents = vec![if system {
        IngressEffectIntent::RouteMucSystemBroadcast {
            room: room(),
            occupants,
            room_generation: EntityGeneration::INITIAL,
            route_identity: identity,
            system_message: Some(
                StoredMessagePayload::try_new(source.clone()).expect("system payload"),
            ),
        }
    } else {
        IngressEffectIntent::RouteMucGroupchat {
            room: room(),
            occupants,
            reflection: submission.sender.clone(),
            room_generation: EntityGeneration::INITIAL,
            route_identity: identity,
        }
    }];
    if !system {
        submission.plan.sanitized_message.from = source.from.clone();
    }
    submission.plan.room_canonical_message = Some(Box::new(source.clone()));
    copies(&mut submission, &source);
    submission
}

fn refresh_digest(submission: &mut IngressSubmission) {
    submission.digest_input = DigestInput::from_parsed(
        &submission.plan.sanitized_message,
        &DigestContext {
            target: submission.target.clone(),
            server_authorities: vec![room()],
            stanza_lang: None,
        },
    )
    .expect("digest");
}

fn copies(submission: &mut IngressSubmission, source: &Message) {
    let [a, b, _] = detached::resources();
    submission.plan.plan = [a, b, submission.sender.clone()]
        .into_iter()
        .map(|resource| {
            let mut message = source.clone();
            message.to = Some(resource.clone().into());
            let policy = if resource == submission.sender {
                PlanSuppressionPolicy::Always
            } else {
                PlanSuppressionPolicy::SenderOnly
            };
            PlannedEffect::new(Effect::External(ExternalEffect::Delivery(
                ExternalDeliveryEffect::QueueDetached {
                    route_identity: None,
                    call_setup: None,
                    bare: resource.to_bare(),
                    resources: vec![resource],
                    stanza: Box::new(Stanza::Message(message)),
                },
            )))
            .with_suppression(policy)
        })
        .collect();
}

fn room_receipt(decision: &IngressDecision, recipient: &FullJid) -> EffectReceiptKey {
    decision
        .route_progress
        .iter()
        .find(|progress| progress.fanout.contains(recipient))
        .expect("recorded recipient obligation")
        .receipt
        .clone()
}

async fn assert_delivery_receipts(
    fixture: &IngressFixture,
    expected: &[(FullJid, EffectReceiptKey)],
) {
    let guard = fixture
        .db
        .guard()
        .await
        .expect("delivery receipt inspection");
    let mut rows = guard
        .query(
            "SELECT resource, kind, semantic_identity_hash FROM ingress_delivery_receipts",
            (),
        )
        .await
        .expect("delivery receipt rows");
    let mut observed = Vec::new();
    while let Some(row) = rows.next().await.expect("delivery receipt row") {
        let resource: String = row.get(0).expect("receipt resource");
        let resource: FullJid = resource.parse().expect("stored full resource");
        let kind: i64 = row.get(1).expect("receipt kind");
        let hash: Vec<u8> = row.get(2).expect("receipt identity");
        let receipt = expected
            .iter()
            .find(|(target, _)| target == &resource)
            .map(|(_, receipt)| receipt)
            .expect("only expected recipient receipts");
        assert_eq!(kind, i64::from(receipt.kind.to_storage()));
        assert_eq!(hash, receipt.semantic_identity_hash);
        observed.push(resource);
    }
    observed.sort();
    let mut expected_resources = expected
        .iter()
        .map(|(resource, _)| resource.clone())
        .collect::<Vec<_>>();
    expected_resources.sort();
    assert_eq!(
        observed, expected_resources,
        "each frozen endpoint carries only its own receipt identity"
    );
}

async fn wire(sm: &InMemorySmSessionRegistry, recipient: &FullJid) -> Message {
    let session = detached::queued(sm, recipient).await;
    assert_eq!(
        session.unacked_stanzas.len(),
        1,
        "exactly one occupant copy"
    );
    let element: minidom::Element = session.unacked_stanzas[0]
        .stanza_xml
        .parse()
        .expect("wire XML");
    Message::try_from(element).expect("wire message")
}

fn assert_wire(message: &Message, recipient: &FullJid, system: bool) {
    assert_eq!(message.type_, MessageType::Groupchat);
    assert_eq!(message.to, Some(recipient.clone().into()));
    assert_eq!(
        message.from,
        Some(if system {
            room().into()
        } else {
            room()
                .with_resource_str("original-nick")
                .expect("room nick")
                .into()
        })
    );
    assert_eq!(
        extract_stanza_ids(message),
        vec![stamp()],
        "one frozen XEP-0359 room authority"
    );
    if !system {
        assert_eq!(
            waddle_xmpp::xep::xep0421::extract_occupant_id_from_message(message),
            Some(occupant_id())
        );
    }
    assert_eq!(
        message
            .bodies
            .get(&xmpp_parsers::message::Lang::new())
            .map(String::as_str),
        Some("frozen content")
    );
    let element: minidom::Element = message.clone().into();
    let mut xml = Vec::new();
    element.write_to(&mut xml).expect("transport encoding");
    assert!(
        !String::from_utf8(xml)
            .expect("UTF-8")
            .contains("romeo@example.com"),
        "anonymous occupant copy cannot leak the real sender anywhere"
    );
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OccupantCase {
    Existing,
    Present,
    Missing,
}

fn set_source(submission: &mut IngressSubmission, source: Message) {
    for intent in &mut submission.plan.intents {
        if let IngressEffectIntent::RouteMucSystemBroadcast { system_message, .. } = intent {
            *system_message =
                Some(StoredMessagePayload::try_new(source.clone()).expect("system source"));
        }
    }
    copies(submission, &source);
    submission.plan.room_canonical_message = Some(Box::new(source));
}

fn occupant_element(message: &Message) -> &minidom::Element {
    let occupants: Vec<_> = message
        .payloads
        .iter()
        .filter(|element| element.is("occupant-id", xep0421::NS_OCCUPANT_ID))
        .collect();
    assert_eq!(
        occupants.len(),
        1,
        "one XEP-0421 occupant-id on queued wire"
    );
    occupants[0]
}

fn assert_same_occupant(original: &Message, rebuilt: &Message) {
    let original = occupant_element(original);
    let rebuilt = occupant_element(rebuilt);
    assert_eq!(original, rebuilt, "frozen occupant-id element is preserved");
    assert_eq!(
        original.attr("id").expect("original id").as_bytes(),
        rebuilt.attr("id").expect("rebuilt id").as_bytes(),
        "opaque occupant-id bytes are preserved"
    );
}

struct Environment {
    connections: ConnectionRegistry,
    sm: Arc<InMemorySmSessionRegistry>,
}
impl RecoveryEnvironment for Environment {
    fn recovery_deps(&self) -> waddle_server::ingress::Deps<'_> {
        let mut deps = waddle_server::ingress::Deps::new(&self.connections, "example.com");
        deps.sm_session_registry = Some(&self.sm);
        deps
    }
}

/// Recovery that can consult the room roster, so XEP-0045 ghost occupants are
/// distinguishable from occupants whose copy is merely undeliverable.
struct RoomEnvironment {
    connections: ConnectionRegistry,
    sm: Arc<InMemorySmSessionRegistry>,
    rooms: kameo::actor::ActorRef<RoomRegistryActor>,
}
impl RecoveryEnvironment for RoomEnvironment {
    fn recovery_deps(&self) -> waddle_server::ingress::Deps<'_> {
        let mut deps = waddle_server::ingress::Deps::new(&self.connections, "example.com");
        deps.sm_session_registry = Some(&self.sm);
        deps.room_registry = Some(&self.rooms);
        deps
    }
}
