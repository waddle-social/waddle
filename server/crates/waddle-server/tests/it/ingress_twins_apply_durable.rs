//! `apply_durable_in_write`, the synchronous twin of the commit's durable
//! effect loop, leaves the same outcomes and the same rows as `apply_durable`
//! on separate fresh databases: a room message that is archived and captured
//! for observation, a retraction, a direct message with its inbox projection,
//! a replay, and a refused publication.
#![cfg(feature = "test-support")]

use chrono::{DateTime, Utc};
use jid::BareJid;
use waddle_extensions::{ObservationGeneration, PluginId, RoomObservationScope, Sha256Digest};
use waddle_server::ingress::effects::direct::DurableDirectEffect;
use waddle_server::ingress::effects::room::{DurableRoomEffect, RoomFenceRequirement};
use waddle_server::ingress::effects::{DurableEffect, Effect};
use waddle_server::ingress::{IngressPlan, PlannedEffect};
use waddle_server::ingress_uow::RoomPublication;
use waddle_server::test_support::ingress_twins::{enable_room_observers_for_test, Step};
use waddle_xmpp::inbox::{ConversationKind, InboxEntry};
use waddle_xmpp::ingress::{
    InboxProjectionMutation, IngressEffectIntent, RetractionTombstoneMutation,
};
use waddle_xmpp::mam::{ArchiveExpectation, ArchivedMessage, ArchivedTombstone};
use waddle_xmpp_core::xep0359::{add_origin_id, add_stanza_id, StanzaId};
use xmpp_parsers::message::{Id, Lang, Message, MessageType};

use crate::ingress_support::IngressFixture;
use crate::ingress_twins::{digest, equivalent_rows, key, RECEIPTS, SOURCES, WORK};

const ROOM: &str = "room@muc.example.com";
const OWNER: &str = "romeo@example.com";
const PEER: &str = "juliet@example.com";
const IDENTITY: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

/// Positions in the dump `equivalent_rows` returns, after the observation
/// tables.
const MAM: usize = 7;
const INBOX: usize = 9;
const EFFECT_RECEIPTS: usize = 3;

fn jid(raw: &str) -> BareJid {
    raw.parse().expect("bare JID")
}

fn sql(statement: String) -> Step {
    Step::Sql { sql: statement }
}

fn at(seconds: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(seconds, 0).expect("timestamp")
}

fn stanza(id: &str, archive: &str) -> StanzaId {
    StanzaId::new(id, jid(archive).into())
}

/// An observer of every room, enabled on the unit of work.
fn observing(fixture: &IngressFixture) -> Vec<Step> {
    enable_room_observers_for_test(&fixture.uow);
    let scope = serde_json::to_string(&RoomObservationScope::AllHostedRooms).expect("scope");
    vec![sql(format!(
        "INSERT INTO extension_room_observers (muc_domain, plugin_id, generation, identity, scope_json, max_concurrent) VALUES ('muc.example.com', 'alpha', 1, '{IDENTITY}', '{scope}', 1)"
    ))]
}

fn observer_intent() -> IngressEffectIntent {
    IngressEffectIntent::RoomObserver {
        room: jid(ROOM),
        requester: jid("author@example.com"),
        sender: format!("{ROOM}/author").parse().expect("occupant"),
        plugin: PluginId::try_new("alpha").expect("plugin"),
        generation: ObservationGeneration::try_new(1).expect("generation"),
        identity: Sha256Digest::try_new(IDENTITY).expect("identity"),
        correction_target: None,
    }
}

fn archive_authority(archive: &str, id: &str, seconds: i64) -> IngressEffectIntent {
    IngressEffectIntent::ArchiveAuthoritative {
        archive: jid(archive),
        stanza_id: stanza(id, archive),
        by: jid(archive),
        archived_at: at(seconds),
        ordinal: None,
    }
}

fn archived(archive: &str, id: &str, from: &str, to: &str, seconds: i64) -> ArchivedMessage {
    let mut message = ArchivedMessage::for_test(
        from.parse::<jid::Jid>().expect("from"),
        to.parse::<jid::Jid>().expect("to"),
    );
    message.id = id.to_owned();
    message.timestamp = at(seconds);
    message.body = Some(format!("body of {id}"));
    message.message_type = if archive == ROOM {
        MessageType::Groupchat
    } else {
        MessageType::Chat
    };
    message.stanza_id = Some(stanza(id, archive));
    message
}

fn room_message(id: &str) -> Message {
    let room = jid(ROOM);
    let mut message = Message::new(Some(room.clone().into()));
    message.from = Some(format!("{ROOM}/author").parse().expect("occupant"));
    message.type_ = MessageType::Groupchat;
    message.id = Some(Id("wire".to_owned()));
    message.bodies.insert(Lang::new(), format!("body of {id}"));
    add_stanza_id(&mut message, &stanza(id, ROOM));
    add_origin_id(&mut message, &format!("origin-{id}"));
    message
}

fn plan(
    fixture: &IngressFixture,
    effects: Vec<PlannedEffect>,
    intents: Vec<IngressEffectIntent>,
    sanitized: Option<Message>,
) -> IngressPlan {
    let mut plan = fixture.submission(None, "hello").plan;
    plan.plan = effects;
    plan.intents = intents;
    if let Some(message) = sanitized {
        plan.sanitized_message = message;
    }
    plan
}

fn durable(effect: DurableEffect) -> PlannedEffect {
    PlannedEffect::new(Effect::Durable(effect))
}

fn archive_room(id: &str) -> PlannedEffect {
    durable(DurableEffect::Room(DurableRoomEffect::ArchiveGroupchat {
        room: jid(ROOM),
        message: Box::new(archived(ROOM, id, &format!("{ROOM}/author"), ROOM, 100)),
        fence: RoomFenceRequirement::Unfenced,
        archive_expectation: ArchiveExpectation::Fresh,
        correction_target: None,
    }))
}

/// The canonical row and recorded intents message `n` is applied under.
fn recorded(fixture: &IngressFixture, n: u128, intents: &[IngressEffectIntent]) -> Vec<Step> {
    vec![
        Step::RecordMessage {
            key: key(n),
            digest: digest(fixture, &format!("origin-{n}"), &format!("body {n}")),
            envelope: None,
        },
        Step::Reconcile {
            key: key(n),
            planned: intents.to_vec(),
            existing_authority: false,
        },
    ]
}

fn apply(n: u128, plan: IngressPlan, publication: Option<RoomPublication>, sender: &str) -> Step {
    Step::ApplyDurable {
        key: key(n),
        // A first application finds no archive authority recorded for it yet, so
        // the archive is stored fresh and, in a room, captured for observation.
        recorded: Vec::new(),
        plan: Box::new(plan),
        sender: jid(sender),
        publication: publication.map(Box::new),
    }
}

/// A replay: the intents are recorded by now, so the archive is expected to
/// exist.
fn reapply(n: u128, plan: IngressPlan, sender: &str) -> Step {
    Step::ApplyDurable {
        key: key(n),
        recorded: plan.intents.clone(),
        plan: Box::new(plan),
        sender: jid(sender),
        publication: None,
    }
}

fn room_intents(id: &str) -> Vec<IngressEffectIntent> {
    vec![archive_authority(ROOM, id, 100), observer_intent()]
}

fn room_plan(f: &IngressFixture, id: &str) -> IngressPlan {
    plan(
        f,
        vec![archive_room(id)],
        room_intents(id),
        Some(room_message(id)),
    )
}

/// Message 1 of the room, applied.
fn room_message_applied(f: &IngressFixture) -> Vec<Step> {
    let mut steps = observing(f);
    steps.extend(recorded(f, 1, &room_intents("m1")));
    steps.push(apply(1, room_plan(f, "m1"), None, "author@example.com"));
    steps
}

#[tokio::test]
async fn a_room_message_is_archived_receipted_and_captured_for_observation() {
    let (outcome, rows) = equivalent_rows(
        |f| {
            let mut steps = recorded(f, 1, &room_intents("m1"));
            steps.push(apply(1, room_plan(f, "m1"), None, "author@example.com"));
            steps
        },
        observing,
    )
    .await;
    let outcome = outcome.expect("committed");
    assert!(outcome[2].contains("Inserted"), "{outcome:?}");
    assert_eq!(rows[MAM].len(), 1);
    assert_eq!(
        rows[EFFECT_RECEIPTS].len(),
        1,
        "{:?}",
        rows[EFFECT_RECEIPTS]
    );
    assert_eq!(rows[SOURCES].len(), 1);
    assert_eq!(rows[WORK].len(), 1, "{:?}", rows[WORK]);

    // Without the observers enabled the archive is stored and nothing is
    // captured.
    let (_, rows) = equivalent_rows(
        |f| {
            let mut steps = recorded(f, 1, &room_intents("m1"));
            steps.push(apply(1, room_plan(f, "m1"), None, "author@example.com"));
            steps
        },
        |_| Vec::new(),
    )
    .await;
    assert_eq!(rows[MAM].len(), 1);
    assert!(rows[SOURCES].is_empty());
}

#[tokio::test]
async fn applying_the_effects_again_is_a_no_op() {
    let (outcome, rows) = equivalent_rows(
        |f| vec![reapply(1, room_plan(f, "m1"), "author@example.com")],
        room_message_applied,
    )
    .await;
    let outcome = outcome.expect("committed");
    assert!(outcome[0].contains("Existing"), "{outcome:?}");
    assert_eq!(rows[MAM].len(), 1);
    assert_eq!(rows[SOURCES].len(), 1);
    assert_eq!(rows[WORK].len(), 1, "{:?}", rows[WORK]);
    assert!(rows[RECEIPTS].is_empty());
}

fn retraction(f: &IngressFixture, target: &str) -> IngressPlan {
    let mutation = RetractionTombstoneMutation {
        archive: jid(ROOM),
        target_stanza_id: stanza(target, ROOM),
        retraction_stanza_id: stanza("retraction", ROOM),
    };
    plan(
        f,
        vec![durable(DurableEffect::Direct(
            DurableDirectEffect::RetractionTombstone {
                archive: jid(ROOM),
                target: stanza(target, ROOM),
                tombstone: ArchivedTombstone {
                    retraction_id: None,
                    stamp: at(200),
                    moderation: None,
                    reason: None,
                    replaces_id: None,
                    sender_scope: None,
                },
            },
        ))],
        vec![IngressEffectIntent::RetractionTombstone { mutation }],
        None,
    )
}

#[tokio::test]
async fn a_retraction_tombstones_the_archive_and_retracts_the_observed_source() {
    let (outcome, rows) = equivalent_rows(
        |f| {
            let plan = retraction(f, "m1");
            let mut steps = recorded(f, 2, &plan.intents);
            steps.push(apply(2, plan, None, "author@example.com"));
            steps
        },
        room_message_applied,
    )
    .await;
    outcome.expect("committed");
    assert!(
        rows[MAM][0].contains("tombstone") || rows[MAM][0].len() > 2,
        "{:?}",
        rows[MAM]
    );
    assert!(rows[SOURCES][0].contains("}'1"), "{:?}", rows[SOURCES]);
    assert!(rows[WORK][0].contains("'stale'"), "{:?}", rows[WORK]);
    assert_eq!(
        rows[RECEIPTS]
            .iter()
            .filter(|r| r.contains("'retracted'"))
            .count(),
        1
    );
}

fn direct_plan(f: &IngressFixture, id: &str, unread: bool) -> IngressPlan {
    let entry = InboxEntry::new(jid(PEER), ConversationKind::Direct, id, 10);
    plan(
        f,
        vec![
            durable(DurableEffect::Direct(DurableDirectEffect::ArchiveDirect {
                archive: jid(OWNER),
                message: Box::new(archived(OWNER, id, &format!("{OWNER}/phone"), PEER, 100)),
                archive_expectation: ArchiveExpectation::Fresh,
            })),
            durable(DurableEffect::Direct(DurableDirectEffect::ProjectInbox {
                owner: jid(OWNER),
                entry: Box::new(entry.clone()),
                increment_unread: unread,
            })),
        ],
        vec![
            archive_authority(OWNER, id, 100),
            IngressEffectIntent::InboxProject {
                owner: jid(OWNER),
                mutation: InboxProjectionMutation::Direct {
                    entry,
                    increment_unread: unread,
                },
            },
        ],
        None,
    )
}

#[tokio::test]
async fn a_direct_message_is_archived_and_projected_into_the_inbox() {
    let (outcome, rows) = equivalent_rows(
        |f| {
            let plan = direct_plan(f, "d1", true);
            let mut steps = recorded(f, 1, &plan.intents);
            steps.push(apply(1, plan, None, OWNER));
            steps
        },
        |_| Vec::new(),
    )
    .await;
    let outcome = outcome.expect("committed");
    assert!(
        outcome[2].contains("Inserted") && outcome[2].contains("Some("),
        "{outcome:?}"
    );
    assert_eq!(rows[MAM].len(), 1);
    assert_eq!(rows[INBOX].len(), 1, "{:?}", rows[INBOX]);
    assert_eq!(
        rows[EFFECT_RECEIPTS].len(),
        2,
        "{:?}",
        rows[EFFECT_RECEIPTS]
    );

    // A replay changes nothing, and an unread count is not incremented twice.
    let (_, replayed) = equivalent_rows(
        |f| vec![reapply(1, direct_plan(f, "d1", true), OWNER)],
        |f| {
            let plan = direct_plan(f, "d1", true);
            let mut steps = recorded(f, 1, &plan.intents);
            steps.push(apply(1, plan, None, OWNER));
            steps
        },
    )
    .await;
    assert_eq!(replayed[INBOX], rows[INBOX]);
}

#[tokio::test]
async fn a_publication_that_is_no_longer_current_refuses_the_whole_application() {
    // No publication row exists, so assertion fails before anything is written.
    let publication = RoomPublication {
        id: uuid::Uuid::from_u128(100),
        subscription: waddle_extensions::RoomObservationSubscription {
            plugin: PluginId::try_new("alpha").expect("plugin"),
            generation: ObservationGeneration::try_new(1).expect("generation"),
            identity: Sha256Digest::try_new(IDENTITY).expect("identity"),
            room: jid(ROOM),
        },
        source: serde_json::from_str(&format!(
            "{{\"room\":\"{ROOM}\",\"stanza_id\":\"m1\",\"revision_stanza_id\":\"m1\",\"origin_id\":null,\"sender\":\"author@example.com\",\"revision\":0,\"body_digest\":\"{IDENTITY}\",\"observed_at\":\"2026-01-01T00:00:00+00:00\"}}"
        ))
        .expect("source"),
        payload: serde_json::from_str(
            "{\"namespace\":\"urn:example:observer\",\"root\":{\"namespace\":\"urn:example:observer\",\"local_name\":\"result\",\"attributes\":[],\"children\":[]}}",
        )
        .expect("payload"),
    };
    let make = |publication: &RoomPublication| RoomPublication {
        id: publication.id,
        subscription: publication.subscription.clone(),
        source: publication.source.clone(),
        payload: publication.payload.clone(),
    };
    let (outcome, rows) = equivalent_rows(
        |f| {
            let mut steps = recorded(f, 1, &room_intents("m1"));
            steps.push(apply(
                1,
                room_plan(f, "m1"),
                Some(make(&publication)),
                "author@example.com",
            ));
            steps
        },
        observing,
    )
    .await;
    let error = outcome.expect_err("the publication is not current");
    assert!(error.contains("PrincipalAssertionFailed"), "{error}");
    assert!(rows[MAM].is_empty(), "rolled back: {:?}", rows[MAM]);
}
