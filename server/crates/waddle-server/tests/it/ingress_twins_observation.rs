//! The synchronous twins of room observation (`capture`, `retract`,
//! `assert_publication`, `mark_published`) leave the same outcomes and the
//! same rows as their awaited functions, on separate fresh databases,
//! including every refusal a capture records.
#![cfg(feature = "test-support")]

use chrono::{DateTime, Utc};
use jid::BareJid;
use uuid::Uuid;
use waddle_extensions::{
    ExtensionPayload, MessageRevision, ObservationGeneration, OriginId as ObservedOrigin,
    PayloadNamespace, PluginId, RoomMessageSource, RoomObservationScope,
    RoomObservationSubscription, Sha256Digest, StanzaId as ObservedStanza, Timestamp, XmlElement,
    XmlNode,
};
use waddle_server::ingress_uow::RoomPublication;
use waddle_server::test_support::ingress_twins::Step;
use waddle_xmpp::ingress::IngressEffectIntent;
use waddle_xmpp_core::xep0359::{add_origin_id, add_stanza_id, StanzaId};
use xmpp_parsers::message::{Id, Lang, Message, MessageType};

use crate::ingress_support::IngressFixture;
use crate::ingress_twins::{
    digest, equivalent, equivalent_rows, key, PUBLICATIONS, RECEIPTS, REVISIONS, SOURCES, WORK,
};

const ROOM: &str = "room@muc.example.com";
const MUC: &str = "muc.example.com";
const AUTHOR: &str = "author@example.com";
const IDENTITY: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn jid(raw: &str) -> BareJid {
    raw.parse().expect("bare JID")
}

fn plugin(name: &str) -> PluginId {
    PluginId::try_new(name).expect("plugin")
}

fn generation(n: u64) -> ObservationGeneration {
    ObservationGeneration::try_new(n).expect("generation")
}

fn sql(statement: impl Into<String>) -> Step {
    Step::Sql {
        sql: statement.into(),
    }
}

fn at(seconds: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(seconds, 0).expect("timestamp")
}

fn observer(name: &str, generation: u64) -> Step {
    let scope = serde_json::to_string(&RoomObservationScope::AllHostedRooms).expect("scope json");
    sql(format!(
        "INSERT INTO extension_room_observers (muc_domain, plugin_id, generation, identity, scope_json, max_concurrent) VALUES ('{MUC}', '{name}', {generation}, '{IDENTITY}', '{scope}', 1)"
    ))
}

fn subscription(name: &str, generation_number: u64) -> RoomObservationSubscription {
    RoomObservationSubscription {
        plugin: plugin(name),
        generation: generation(generation_number),
        identity: Sha256Digest::try_new(IDENTITY).expect("identity"),
        room: jid(ROOM),
    }
}

/// What a captured room message carries.
#[derive(Clone)]
struct Wire {
    stanza: Option<&'static str>,
    origin: Option<&'static str>,
    body: &'static str,
    /// The wire id a correction replaces.
    replaces: Option<&'static str>,
}

fn wire(stanza: &'static str, origin: &'static str, body: &'static str) -> Wire {
    Wire {
        stanza: Some(stanza),
        origin: Some(origin),
        body,
        replaces: None,
    }
}

impl Wire {
    fn message(&self) -> Message {
        let room = jid(ROOM);
        let mut message = Message::new(Some(room.clone().into()));
        message.from = Some(format!("{ROOM}/author").parse().expect("occupant"));
        message.type_ = MessageType::Groupchat;
        message.id = Some(Id("wire".to_owned()));
        message.bodies.insert(Lang::new(), self.body.to_owned());
        if let Some(stanza) = self.stanza {
            add_stanza_id(&mut message, &StanzaId::new(stanza, room.into()));
        }
        if let Some(origin) = self.origin {
            add_origin_id(&mut message, origin);
        }
        if let Some(replaces) = self.replaces {
            waddle_xmpp::xep::xep0308::set_correction(&mut message, replaces);
        }
        message
    }
}

fn intents_for(plugins: &[&str]) -> Vec<IngressEffectIntent> {
    plugins
        .iter()
        .map(|name| IngressEffectIntent::RoomObserver {
            room: jid(ROOM),
            requester: jid(AUTHOR),
            sender: format!("{ROOM}/author").parse().expect("occupant"),
            plugin: plugin(name),
            generation: generation(1),
            identity: Sha256Digest::try_new(IDENTITY).expect("identity"),
            correction_target: None,
        })
        .collect()
}

/// One capture of message `n` by `sender`, in a room that named `target` as
/// the authoritative target of the correction it carries.
fn capture_step(
    n: u128,
    wire: &Wire,
    plugins: &[&str],
    sender: &str,
    target: Option<&str>,
) -> Step {
    Step::Capture {
        key: key(n),
        room: jid(ROOM),
        message: Box::new(wire.message()),
        sender: jid(sender),
        intents: intents_for(plugins),
        observed_at: at(1_000 + n as i64),
        correction_target: target.map(|id| StanzaId::new(id, jid(ROOM).into())),
    }
}

/// The canonical row and observer intents message `n` is captured under.
fn arrive(fixture: &IngressFixture, n: u128, plugins: &[&str]) -> Vec<Step> {
    vec![
        Step::RecordMessage {
            key: key(n),
            digest: digest(fixture, &format!("origin-{n}"), &format!("body {n}")),
            envelope: None,
        },
        Step::Reconcile {
            key: key(n),
            planned: intents_for(plugins),
            existing_authority: false,
        },
    ]
}

fn capture(fixture: &IngressFixture, n: u128, wire: &Wire, plugins: &[&str]) -> Vec<Step> {
    let mut steps = arrive(fixture, n, plugins);
    steps.push(capture_step(n, wire, plugins, AUTHOR, None));
    steps
}

fn correction(stanza: &'static str, origin: &'static str, body: &'static str) -> Wire {
    Wire {
        replaces: Some("wire"),
        ..wire(stanza, origin, body)
    }
}

/// The receipts the rows hold, by category.
fn receipts(rows: &[Vec<String>], category: &str) -> usize {
    rows[RECEIPTS]
        .iter()
        .filter(|row| row.contains(&format!("'{category}'")))
        .count()
}

/// Every plugin of the capture recorded `category`, and nothing was scheduled.
fn refused_with(rows: &[Vec<String>], category: &str, count: usize) {
    assert_eq!(receipts(rows, category), count, "{:?}", rows[RECEIPTS]);
    assert_eq!(rows[RECEIPTS].len(), count, "{:?}", rows[RECEIPTS]);
    assert!(rows[WORK].is_empty(), "no work: {:?}", rows[WORK]);
}

fn work_with(rows: &[Vec<String>], status: &str) -> usize {
    rows[WORK]
        .iter()
        .filter(|row| row.contains(&format!("'{status}'")))
        .count()
}

#[tokio::test]
async fn capture_schedules_work_for_each_active_observer_once() {
    let message = wire("stanza-1", "origin-1", "hello room");
    let (outcome, rows) = equivalent_rows(
        |f| {
            let mut steps = capture(f, 1, &message, &["beta", "alpha"]);
            // A replay finds the source and the work already there.
            steps.push(capture_step(1, &message, &["beta", "alpha"], AUTHOR, None));
            steps
        },
        |_| vec![observer("alpha", 1), observer("beta", 1)],
    )
    .await;
    assert_eq!(outcome.expect("committed").len(), 4);
    assert_eq!(rows[SOURCES].len(), 1, "{:?}", rows[SOURCES]);
    assert_eq!(rows[REVISIONS].len(), 1);
    assert_eq!(rows[WORK].len(), 2, "{:?}", rows[WORK]);
    assert_eq!(work_with(&rows, "pending"), 2);
    assert!(rows[RECEIPTS].is_empty());
}

#[tokio::test]
async fn capture_records_why_a_message_is_not_observed() {
    let setup = |_: &IngressFixture| vec![observer("alpha", 1)];

    // The observer the frozen intent names is not the configured one.
    let (_, rows) = equivalent_rows(
        |f| capture(f, 1, &wire("stanza-1", "origin-1", "hello"), &["ghost"]),
        setup,
    )
    .await;
    refused_with(&rows, "subscription_unavailable", 1);
    assert!(rows[SOURCES].is_empty());

    // Nothing is frozen for this room: nothing to record.
    let (_, rows) = equivalent_rows(
        |f| capture(f, 1, &wire("stanza-1", "origin-1", "hello"), &[]),
        setup,
    )
    .await;
    refused_with(&rows, "", 0);
    assert!(rows[SOURCES].is_empty());

    let mut no_stanza = wire("stanza-1", "origin-1", "hello");
    no_stanza.stanza = None;
    let (_, rows) = equivalent_rows(
        |f| capture(f, 1, &no_stanza, &["alpha", "beta"]),
        |_| vec![observer("alpha", 1), observer("beta", 1)],
    )
    .await;
    refused_with(&rows, "missing_room_stanza_id", 2);

    let (_, rows) = equivalent_rows(
        |f| capture(f, 1, &wire("stanza-1", "origin-1", "  "), &["alpha"]),
        setup,
    )
    .await;
    refused_with(&rows, "empty_body", 1);

    let mut no_origin = wire("stanza-1", "origin-1", "hello");
    no_origin.origin = None;
    let (_, rows) = equivalent_rows(|f| capture(f, 1, &no_origin, &["alpha"]), setup).await;
    refused_with(&rows, "missing_origin_id", 1);
    assert!(rows[SOURCES].is_empty());
}

#[tokio::test]
async fn capture_refuses_a_source_whose_identity_changed() {
    // The same canonical key captured again under another origin id.
    let outcome = equivalent(
        |f| {
            let mut steps = capture(f, 1, &wire("stanza-1", "origin-1", "hello"), &["alpha"]);
            steps.push(capture_step(
                1,
                &wire("stanza-1", "origin-2", "hello"),
                &["alpha"],
                AUTHOR,
                None,
            ));
            steps
        },
        |_| vec![observer("alpha", 1)],
    )
    .await;
    let error = outcome.expect_err("the identity conflicts");
    assert!(error.contains("SourceConflict"), "{error}");
}

/// An observer and the first message of the room, captured.
fn first_message(f: &IngressFixture) -> Vec<Step> {
    let mut steps = vec![observer("alpha", 1)];
    steps.extend(capture(
        f,
        1,
        &wire("stanza-1", "origin-1", "first"),
        &["alpha"],
    ));
    steps
}

#[tokio::test]
async fn a_correction_revises_the_source_and_supersedes_its_work() {
    let revised = correction("stanza-2", "origin-2", "second");
    let (outcome, rows) = equivalent_rows(
        |f| {
            let mut steps = arrive(f, 2, &["alpha"]);
            steps.push(capture_step(
                2,
                &revised,
                &["alpha"],
                AUTHOR,
                Some("stanza-1"),
            ));
            steps
        },
        first_message,
    )
    .await;
    outcome.expect("committed");
    assert_eq!(rows[SOURCES].len(), 1);
    assert!(
        rows[SOURCES][0].contains("'stanza-2'"),
        "{:?}",
        rows[SOURCES]
    );
    assert_eq!(rows[REVISIONS].len(), 2, "{:?}", rows[REVISIONS]);
    assert_eq!(rows[WORK].len(), 2, "{:?}", rows[WORK]);
    assert_eq!(work_with(&rows, "stale"), 1);
    assert_eq!(receipts(&rows, "superseded"), 1);

    // The same revision again, named by either of its ids, leaves the source
    // as it is.
    let (_, rows) = equivalent_rows(
        |f| {
            let mut steps = arrive(f, 2, &["alpha"]);
            steps.push(capture_step(
                2,
                &revised,
                &["alpha"],
                AUTHOR,
                Some("stanza-1"),
            ));
            steps.push(capture_step(
                2,
                &revised,
                &["alpha"],
                AUTHOR,
                Some("stanza-1"),
            ));
            steps.push(capture_step(
                2,
                &revised,
                &["alpha"],
                AUTHOR,
                Some("stanza-2"),
            ));
            steps
        },
        first_message,
    )
    .await;
    assert_eq!(rows[WORK].len(), 2, "{:?}", rows[WORK]);
    assert_eq!(receipts(&rows, "superseded"), 1);

    // With no active observer the accepted correction still advances the
    // tracked source.
    let (_, rows) = equivalent_rows(
        |f| {
            let mut steps = arrive(f, 2, &[]);
            steps.push(capture_step(2, &revised, &[], AUTHOR, Some("stanza-1")));
            steps
        },
        first_message,
    )
    .await;
    assert!(
        rows[SOURCES][0].contains("'stanza-2'"),
        "{:?}",
        rows[SOURCES]
    );
    assert_eq!(receipts(&rows, "superseded"), 1);
    assert_eq!(rows[WORK].len(), 1);
}

#[tokio::test]
async fn a_correction_that_cannot_revise_a_source_is_recorded_as_refused() {
    let corrected = |f: &IngressFixture, sender: &str, target: Option<&str>| {
        let mut steps = arrive(f, 2, &["alpha"]);
        steps.push(capture_step(
            2,
            &correction("stanza-2", "origin-2", "second"),
            &["alpha"],
            sender,
            target,
        ));
        steps
    };
    let refused = |rows: &[Vec<String>], category: &str| {
        assert_eq!(receipts(rows, category), 1, "{:?}", rows[RECEIPTS]);
        assert_eq!(rows[WORK].len(), 1, "no new work: {:?}", rows[WORK]);
    };

    let (_, rows) = equivalent_rows(|f| corrected(f, AUTHOR, None), first_message).await;
    refused(&rows, "missing_authoritative_correction_target");

    let (_, rows) =
        equivalent_rows(|f| corrected(f, AUTHOR, Some("stanza-x")), first_message).await;
    refused(&rows, "unknown_correction_target");

    // Another sender cannot revise the author's message.
    let (_, rows) = equivalent_rows(
        |f| corrected(f, "mallory@example.com", Some("stanza-1")),
        first_message,
    )
    .await;
    refused(&rows, "unknown_correction_target");

    let (_, rows) = equivalent_rows(
        |f| corrected(f, AUTHOR, Some("stanza-1")),
        |f| {
            let mut steps = first_message(f);
            steps.push(Step::Retract {
                room: jid(ROOM),
                target: StanzaId::new("stanza-1", jid(ROOM).into()),
                now_ms: 5_000,
            });
            steps
        },
    )
    .await;
    assert_eq!(
        receipts(&rows, "retracted_source"),
        1,
        "{:?}",
        rows[RECEIPTS]
    );
}

#[tokio::test]
async fn retraction_stales_the_work_of_the_source_once() {
    let retract = |room: &str, stanza: &str| Step::Retract {
        room: jid(ROOM),
        target: StanzaId::new(stanza, jid(room).into()),
        now_ms: 5_000,
    };
    let setup = |f: &IngressFixture| {
        let mut steps = vec![observer("alpha", 1), observer("beta", 1)];
        steps.extend(capture(
            f,
            1,
            &wire("stanza-1", "origin-1", "first"),
            &["alpha", "beta"],
        ));
        steps
    };
    let (outcome, rows) = equivalent_rows(
        |_| {
            vec![
                retract(ROOM, "stanza-1"),
                // Already retracted, or unknown: nothing more.
                retract(ROOM, "stanza-1"),
                retract(ROOM, "stanza-x"),
            ]
        },
        setup,
    )
    .await;
    assert_eq!(outcome.expect("committed").len(), 3);
    assert!(rows[SOURCES][0].contains("}'1"), "{:?}", rows[SOURCES]);
    assert_eq!(receipts(&rows, "retracted"), 2, "{:?}", rows[RECEIPTS]);
    assert_eq!(work_with(&rows, "stale"), 2);

    // A stanza id another service minted names no source here.
    let (_, rows) = equivalent_rows(
        |_| {
            vec![Step::Retract {
                room: jid(ROOM),
                target: StanzaId::new("stanza-1", jid("other@muc.example.com").into()),
                now_ms: 5_000,
            }]
        },
        setup,
    )
    .await;
    assert_eq!(receipts(&rows, "retracted"), 0);
    assert_eq!(work_with(&rows, "pending"), 2);
}

// Publications.

fn source() -> RoomMessageSource {
    RoomMessageSource {
        room: jid(ROOM),
        stanza_id: ObservedStanza::try_new("stanza-1").expect("stanza id"),
        revision_stanza_id: ObservedStanza::try_new("stanza-1").expect("stanza id"),
        origin_id: Some(ObservedOrigin::try_new("origin-1").expect("origin id")),
        sender: jid(AUTHOR),
        revision: MessageRevision::new(0),
        body_digest: Sha256Digest::try_new(IDENTITY).expect("digest"),
        observed_at: Timestamp::try_new("2026-01-01T00:00:00+00:00").expect("timestamp"),
    }
}

fn payload(text: &str) -> ExtensionPayload {
    let namespace = PayloadNamespace::try_new("urn:example:observer").expect("namespace");
    ExtensionPayload::try_new(
        namespace.clone(),
        XmlElement {
            namespace,
            local_name: "result".to_owned(),
            attributes: Vec::new(),
            children: vec![XmlNode::Text(text.to_owned())],
        },
    )
    .expect("payload")
}

fn publication(id: u128, text: &str) -> RoomPublication {
    RoomPublication {
        id: Uuid::from_u128(id),
        subscription: subscription("alpha", 1),
        source: source(),
        payload: payload(text),
    }
}

/// An observer, the source of message 1 and the publication `100` of its
/// result.
fn published_source(retracted: u8, status: &str, observer_generation: u64) -> Vec<Step> {
    let source_json = serde_json::to_string(&source()).expect("source json");
    let source_key = Uuid::from_u128(1);
    vec![
        observer("alpha", observer_generation),
        sql(format!(
            "INSERT INTO extension_room_sources (source_key, room_jid, sender_jid, root_stanza_id, revision_stanza_id, root_origin_id, revision, source_json, retracted, captured_at_ms) VALUES ('{source_key}', '{ROOM}', '{AUTHOR}', 'stanza-1', 'stanza-1', 'origin-1', 0, '{source_json}', {retracted}, 1)",
        )),
        sql(format!(
            "INSERT INTO extension_room_publications (id, work_id, output_index, source_key, plugin_id, generation, identity, room_jid, revision, source_json, payload_json, status) VALUES ('{}', '{}', 0, '{source_key}', 'alpha', 1, '{IDENTITY}', '{ROOM}', 0, '{source_json}', '{}', '{status}')",
            Uuid::from_u128(100),
            Uuid::from_u128(200),
            serde_json::to_string(&payload("scored")).expect("payload json"),
        )),
    ]
}

fn assert_publication(id: u128, text: &str) -> Step {
    Step::AssertPublication {
        publication: Box::new(publication(id, text)),
    }
}

#[tokio::test]
async fn a_publication_is_asserted_only_while_it_is_the_pending_result_of_the_current_source() {
    for (expected, id, text, retracted, status, observer_generation) in [
        ("true", 100, "scored", 0, "pending", 1),
        // Another payload than the stored result.
        ("false", 100, "other", 0, "pending", 1),
        // No such publication.
        ("false", 101, "scored", 0, "pending", 1),
        // Already settled.
        ("false", 100, "scored", 0, "published", 1),
        ("false", 100, "scored", 0, "stale", 1),
        // The source was retracted.
        ("false", 100, "scored", 1, "pending", 1),
        // The observer moved to another generation.
        ("false", 100, "scored", 0, "pending", 2),
    ] {
        let outcome = equivalent(
            |_| vec![assert_publication(id, text)],
            |_| published_source(retracted, status, observer_generation),
        )
        .await
        .expect("committed");
        assert_eq!(outcome, [expected], "{id} {text} {retracted} {status}");
    }
}

#[tokio::test]
async fn marking_a_publication_published_settles_it_once() {
    let (outcome, rows) = equivalent_rows(
        |_| {
            vec![
                assert_publication(100, "scored"),
                Step::MarkPublished {
                    id: Uuid::from_u128(100),
                    now_ms: 7_000,
                },
                Step::MarkPublished {
                    id: Uuid::from_u128(100),
                    now_ms: 8_000,
                },
                Step::MarkPublished {
                    id: Uuid::from_u128(101),
                    now_ms: 8_000,
                },
            ]
        },
        |_| published_source(0, "pending", 1),
    )
    .await;
    assert_eq!(
        outcome.expect("committed"),
        ["true", "true", "false", "false"]
    );
    assert_eq!(rows[PUBLICATIONS].len(), 1);
    assert!(
        rows[PUBLICATIONS][0].contains("'published'") && rows[PUBLICATIONS][0].contains("7000"),
        "{:?}",
        rows[PUBLICATIONS]
    );
}
