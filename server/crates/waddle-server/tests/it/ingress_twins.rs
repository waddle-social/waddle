//! The synchronous twins of the canonical message, alias, effect intent and
//! receipt repositories leave the same outcomes and the same rows as their
//! awaited functions, on separate fresh databases, including the conflict and
//! rollback paths.
#![cfg(feature = "test-support")]

use jid::BareJid;
use uuid::Uuid;
use waddle_server::ingress_substrate::MessageEnvelope;
use waddle_server::ingress_uow::initialize_room_observations;
use waddle_server::test_support::ingress_twins::{run_steps_for_test, Step, Via};
use waddle_xmpp::ingress::{
    EffectMessageIdentity, IngressEffectIntent, MessageKey, NormalizedTarget,
    PendingDeliveryMutation, SemanticDigest,
};
use waddle_xmpp::protocol::CarbonKind;
use waddle_xmpp_core::xep0359::OriginId;

use crate::ingress_support::IngressFixture;
use crate::writer_support::text_rows;

const DUMPS: [&str; 18] = [
    "SELECT quote(message_key)||quote(digest)||quote(envelope_version)||quote(envelope)||(terminal_at IS NOT NULL)||(retention_eligible_at IS NOT NULL) FROM ingress_messages ORDER BY message_key",
    "SELECT quote(alias_key_hash)||quote(sender_bare_jid)||quote(target_kind)||quote(target_jid)||quote(origin_id)||quote(message_key) FROM ingress_origin_aliases ORDER BY alias_key_hash",
    "SELECT quote(message_key)||quote(effect_ordinal)||quote(kind)||quote(semantic_identity_hash)||quote(payload) FROM ingress_effect_intents ORDER BY message_key, effect_ordinal",
    "SELECT quote(message_key)||quote(kind)||quote(semantic_identity_hash)||quote(policy_discard_reason) FROM ingress_effect_receipts ORDER BY message_key, kind, semantic_identity_hash",
    "SELECT quote(message_key)||quote(resource) FROM ingress_delivery_receipts ORDER BY message_key, resource",
    "SELECT quote(sm_ingress_id)||quote(stream_id)||quote(checkpoint_h)||quote(wire_generation)||quote(handled_ordinal)||quote(row_revision) FROM ingress_sm_streams ORDER BY stream_id",
    "SELECT quote(sm_ingress_id)||quote(wire_h)||quote(wire_generation)||quote(ingress_ordinal)||quote(message_key) FROM ingress_sm_refs ORDER BY sm_ingress_id, ingress_ordinal",
    "SELECT quote(id)||quote(room_jid)||quote(timestamp)||quote(from_jid)||quote(to_jid)||quote(body)||quote(stanza_id)||quote(thread_id)||quote(parent_thread_id)||quote(reply_to_id)||quote(reply_to_jid)||quote(origin_id)||quote(message_type)||quote(stanza_xml)||quote(rich_payload)||quote(archive_seq) FROM mam_messages ORDER BY id",
    "SELECT quote(archive_jid)||quote(next_seq) FROM mam_archive_sequences ORDER BY archive_jid",
    "SELECT quote(user_jid)||quote(partner_jid)||quote(thread_id)||quote(kind)||quote(last_stanza_id)||quote(last_updated)||quote(unread)||quote(preview)||quote(thread_title)||quote(reply_count)||quote(author)||quote(call_thread_kind)||quote(call_thread_media)||quote(call_ended_at)||quote(call_duration)||quote(read_ordinal) FROM inbox_entries ORDER BY user_jid, partner_jid, thread_id",
    "SELECT quote(message_key)||quote(recipient_bare_jid)||quote(room_jid)||quote(thread_id)||quote(stanza_id_by)||quote(stanza_id)||quote(sender_jid)||quote(is_live_occupant)||quote(room_members_only)||quote(sender_can_broadcast_channel_mention)||quote(created_at_ms)||quote(completed_at_ms) FROM groupchat_notification_recovery ORDER BY recipient_bare_jid, room_jid, thread_id, stanza_id_by, stanza_id",
    "SELECT quote(delivery_key)||quote(message_key)||quote(row_revision) FROM ingress_deliveries ORDER BY delivery_key",
    "SELECT quote(muc_domain)||quote(plugin_id)||quote(generation)||quote(identity)||quote(scope_json)||quote(max_concurrent) FROM extension_room_observers ORDER BY muc_domain, plugin_id",
    "SELECT quote(source_key)||quote(room_jid)||quote(sender_jid)||quote(root_stanza_id)||quote(revision_stanza_id)||quote(root_origin_id)||quote(revision)||quote(source_json)||quote(retracted)||quote(captured_at_ms) FROM extension_room_sources ORDER BY source_key",
    "SELECT quote(room_jid)||quote(room_stanza_id)||quote(source_key) FROM extension_room_source_revisions ORDER BY room_jid, room_stanza_id",
    // The work row's id is minted, so it is left out of the comparison.
    "SELECT quote(source_key)||quote(message_key)||quote(plugin_id)||quote(generation)||quote(identity)||quote(room_jid)||quote(revision)||quote(source_json)||quote(body)||quote(status)||quote(attempt)||quote(due_at_ms)||quote(lease_id)||quote(terminal_category)||quote(settled_at_ms) FROM extension_room_observation_work ORDER BY source_key, plugin_id, generation, revision",
    "SELECT quote(id)||quote(work_id)||quote(source_key)||quote(revision)||quote(status)||quote(settled_at_ms) FROM extension_room_publications ORDER BY id",
    "SELECT quote(plugin_id)||quote(generation)||quote(room_jid)||quote(message_key)||quote(category)||quote(recorded_at_ms) FROM extension_room_observation_receipts ORDER BY plugin_id, generation, room_jid, message_key",
];

pub(crate) fn key(n: u128) -> MessageKey {
    MessageKey::from_storage(Uuid::from_u128(n))
}

pub(crate) fn digest(fixture: &IngressFixture, origin: &str, body: &str) -> SemanticDigest {
    waddle_xmpp::ingress::digest::v1::digest(&fixture.submission(Some(origin), body).digest_input)
}

pub(crate) fn envelope(fixture: &IngressFixture, body: &str) -> MessageEnvelope {
    MessageEnvelope::new(fixture.submission(None, body).plan.sanitized_message)
}

pub(crate) fn sender() -> BareJid {
    "romeo@example.com".parse().expect("sender")
}

pub(crate) fn target() -> NormalizedTarget {
    NormalizedTarget::Bare("juliet@example.com".parse().expect("target"))
}

fn carbons(kind: CarbonKind, resource: &str) -> IngressEffectIntent {
    let owner = sender();
    IngressEffectIntent::RelayCarbons {
        owner: owner.clone(),
        exclude: vec![format!("romeo@example.com/{resource}")
            .parse()
            .expect("resource")],
        kind,
    }
}

fn route(recipient: &str) -> IngressEffectIntent {
    IngressEffectIntent::RouteDirect {
        recipient: recipient.parse().expect("recipient"),
        fanout: Vec::new(),
        prepared: None,
        route_identity: EffectMessageIdentity::CaptureOrdinal(0),
    }
}

/// The rows of the room observation tables in [`equivalent_rows`]'s dump.
pub(crate) const SOURCES: usize = 13;
pub(crate) const REVISIONS: usize = 14;
pub(crate) const WORK: usize = 15;
pub(crate) const PUBLICATIONS: usize = 16;
pub(crate) const RECEIPTS: usize = 17;

/// Run the scenario through both paths on fresh databases and require the
/// same outcome and the same rows. The scenario may differ between runs only
/// in what the fixture derives, so it is built per fixture.
pub(crate) async fn equivalent(
    scenario: impl Fn(&IngressFixture) -> Vec<Step>,
    setup: impl Fn(&IngressFixture) -> Vec<Step>,
) -> Result<Vec<String>, String> {
    equivalent_rows(scenario, setup).await.0
}

/// [`equivalent`], and the rows both paths left, one list per entry of
/// [`DUMPS`].
pub(crate) async fn equivalent_rows(
    scenario: impl Fn(&IngressFixture) -> Vec<Step>,
    setup: impl Fn(&IngressFixture) -> Vec<Step>,
) -> (Result<Vec<String>, String>, Vec<Vec<String>>) {
    let mut results = Vec::new();
    for via in [Via::Awaited, Via::Closure] {
        let fixture = IngressFixture::sqlite().await;
        initialize_room_observations(&fixture.db)
            .await
            .expect("room observation schema");
        run_steps_for_test(&fixture.uow, via, setup(&fixture))
            .await
            .expect("setup");
        let outcome = run_steps_for_test(&fixture.uow, via, scenario(&fixture))
            .await
            .map_err(|error| format!("{error:?}"));
        let mut rows = Vec::new();
        for dump in DUMPS {
            rows.push(text_rows(&fixture, dump).await);
        }
        results.push((outcome, rows));
        fixture.close().await;
    }
    let (closure, awaited) = (
        results.pop().expect("closure"),
        results.pop().expect("awaited"),
    );
    assert_eq!(awaited.0, closure.0, "outcomes differ");
    assert_eq!(
        awaited
            .1
            .iter()
            .map(|rows| without_wall_clock(rows))
            .collect::<Vec<_>>(),
        closure
            .1
            .iter()
            .map(|rows| without_wall_clock(rows))
            .collect::<Vec<_>>(),
        "rows differ"
    );
    awaited
}

/// `apply_durable` stamps retractions with the wall clock, which two runs
/// cannot share. A stored epoch-millisecond reading is thirteen digits; the
/// explicit times scenarios use are shorter.
fn without_wall_clock(rows: &[String]) -> Vec<String> {
    rows.iter()
        .map(|row| {
            let digits = row.len() - row.trim_end_matches(|c: char| c.is_ascii_digit()).len();
            if digits >= 13 {
                format!("{}<now>", &row[..row.len() - 13])
            } else {
                row.clone()
            }
        })
        .collect()
}

pub(crate) fn nothing(_: &IngressFixture) -> Vec<Step> {
    Vec::new()
}

#[tokio::test]
async fn record_message_inserts_completes_and_rejects_a_changed_digest() {
    let outcome = equivalent(
        |f| {
            vec![
                Step::RecordMessage {
                    key: key(1),
                    digest: digest(f, "a", "one"),
                    envelope: None,
                },
                Step::RecordMessage {
                    key: key(1),
                    digest: digest(f, "a", "one"),
                    envelope: Some(envelope(f, "one")),
                },
                Step::RecordMessage {
                    key: key(1),
                    digest: digest(f, "a", "one"),
                    envelope: Some(envelope(f, "one")),
                },
            ]
        },
        nothing,
    )
    .await;
    assert_eq!(outcome.expect("committed").len(), 3);

    let conflict = equivalent(
        |f| {
            vec![
                Step::RecordMessage {
                    key: key(1),
                    digest: digest(f, "a", "one"),
                    envelope: None,
                },
                Step::RecordMessage {
                    key: key(1),
                    digest: digest(f, "a", "two"),
                    envelope: None,
                },
            ]
        },
        nothing,
    )
    .await;
    assert!(
        conflict.is_err(),
        "a changed digest conflicts and rolls the first record back"
    );

    let envelope_conflict = equivalent(
        |f| {
            vec![
                Step::RecordMessage {
                    key: key(1),
                    digest: digest(f, "a", "one"),
                    envelope: Some(envelope(f, "one")),
                },
                Step::RecordMessage {
                    key: key(1),
                    digest: digest(f, "a", "one"),
                    envelope: Some(envelope(f, "other")),
                },
            ]
        },
        nothing,
    )
    .await;
    assert!(envelope_conflict.is_err());
}

#[tokio::test]
async fn alias_resolution_inserts_finds_and_conflicts() {
    let alias = |f: &IngressFixture, mint: u128, body: &str| Step::ResolveAlias {
        sender: sender(),
        target: target(),
        origin: OriginId::new("origin-1".to_owned()),
        digest: digest(f, "origin-1", body),
        mint: key(mint),
    };
    let outcome = equivalent(
        |f| vec![alias(f, 1, "one"), alias(f, 2, "one"), alias(f, 3, "two")],
        nothing,
    )
    .await
    .expect("committed");
    assert!(outcome[0].contains("Inserted"), "{outcome:?}");
    assert!(outcome[1].contains("Existing"), "{outcome:?}");
    assert!(outcome[2].contains("Conflict"), "{outcome:?}");
}

#[tokio::test]
async fn relayed_alias_proves_only_the_recorded_parent_and_digest() {
    let setup = |f: &IngressFixture| {
        vec![Step::ResolveAlias {
            sender: sender(),
            target: target(),
            origin: OriginId::new("origin-1".to_owned()),
            digest: digest(f, "origin-1", "one"),
            mint: key(1),
        }]
    };
    let assert_alias = |f: &IngressFixture, parent: u128, body: &str| Step::AssertRelayedAlias {
        key: key(parent),
        sender: sender(),
        target: target(),
        origin: OriginId::new("origin-1".to_owned()),
        digest: digest(f, "origin-1", body),
    };
    equivalent(|f| vec![assert_alias(f, 1, "one")], setup)
        .await
        .expect("the recorded parent is proven");
    assert!(equivalent(|f| vec![assert_alias(f, 1, "two")], setup)
        .await
        .is_err());
    assert!(equivalent(|f| vec![assert_alias(f, 9, "one")], setup)
        .await
        .is_err());
}

#[tokio::test]
async fn room_envelope_and_terminal_reopening_match() {
    let setup = |f: &IngressFixture| {
        vec![Step::RecordMessage {
            key: key(1),
            digest: digest(f, "a", "one"),
            envelope: Some(envelope(f, "one")),
        }]
    };
    equivalent(
        |f| {
            vec![
                Step::RecordRoomEnvelope {
                    key: key(1),
                    envelope: envelope(f, "one"),
                },
                Step::RecordRoomEnvelope {
                    key: key(1),
                    envelope: envelope(f, "one"),
                },
                Step::ClearTerminal { key: key(1) },
            ]
        },
        setup,
    )
    .await
    .expect("committed");
    assert!(equivalent(
        |f| vec![Step::RecordRoomEnvelope {
            key: key(9),
            envelope: envelope(f, "one")
        }],
        setup
    )
    .await
    .is_err());
    assert!(
        equivalent(|_| vec![Step::ClearTerminal { key: key(9) }], setup)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn reconcile_inserts_omissions_and_reports_each_verdict() {
    let setup = |f: &IngressFixture| {
        vec![Step::RecordMessage {
            key: key(1),
            digest: digest(f, "a", "one"),
            envelope: None,
        }]
    };
    let first = carbons(CarbonKind::Sent, "phone");
    let second = carbons(CarbonKind::Received, "tablet");
    let outcome = equivalent(
        |_| {
            vec![
                Step::Reconcile {
                    key: key(1),
                    planned: vec![first.clone()],
                    existing_authority: false,
                },
                Step::Reconcile {
                    key: key(1),
                    planned: vec![first.clone()],
                    existing_authority: true,
                },
                Step::Reconcile {
                    key: key(1),
                    planned: vec![first.clone(), route("juliet@example.com")],
                    existing_authority: true,
                },
                Step::Reconcile {
                    key: key(1),
                    planned: vec![second.clone()],
                    existing_authority: true,
                },
            ]
        },
        setup,
    )
    .await
    .expect("committed");
    assert!(outcome[0].contains("FirstCommit"), "{outcome:?}");
    assert!(outcome[1].contains("Consistent"), "{outcome:?}");
    assert!(outcome[2].contains("Repaired"), "{outcome:?}");
    assert!(outcome[3].contains("Divergent"), "{outcome:?}");

    assert!(equivalent(
        |_| vec![Step::Reconcile {
            key: key(9),
            planned: vec![first.clone()],
            existing_authority: false
        }],
        setup
    )
    .await
    .is_err());
}

#[tokio::test]
async fn receipts_policy_discard_progress_and_storage_hint_settlement_match() {
    let direct = route("juliet@example.com");
    let setup = |f: &IngressFixture| {
        vec![
            Step::RecordMessage {
                key: key(1),
                digest: digest(f, "a", "one"),
                envelope: None,
            },
            Step::Reconcile {
                key: key(1),
                planned: vec![route("juliet@example.com"), route("mercutio@example.com")],
                existing_authority: false,
            },
        ]
    };
    let discarded = route("mercutio@example.com");
    let outcome = equivalent(
        |_| {
            vec![
                Step::ReceiptsComplete { key: key(1) },
                Step::RecordReceipt {
                    key: key(1),
                    intent: direct.clone(),
                },
                Step::PolicyDiscard {
                    key: key(1),
                    intent: discarded.clone(),
                },
                Step::PolicyDiscard {
                    key: key(1),
                    intent: discarded.clone(),
                },
                Step::ReceiptsComplete { key: key(1) },
                Step::LoadProgress { key: key(1) },
            ]
        },
        setup,
    )
    .await
    .expect("committed");
    assert_eq!(outcome[0], "false");
    assert_eq!(outcome[4], "true");

    // An empty fan-out proves nothing, so the hint records a policy discard.
    equivalent(
        |_| {
            vec![Step::StorageHintSettle {
                key: key(1),
                intent: direct.clone(),
            }]
        },
        setup,
    )
    .await
    .expect("committed");
}

#[tokio::test]
async fn invitation_receipts_repair_only_a_half_persisted_pair() {
    let invitee: BareJid = "mercutio@example.com".parse().expect("invitee");
    let ledger = IngressEffectIntent::MucInviteLedger {
        mutation: waddle_xmpp::ingress::MucInviteLedgerMutation {
            room: "room@muc.example.com".parse().expect("room"),
            invitee: "juliet@example.com".parse().expect("invitee"),
            inviter: invitee.clone(),
            action: waddle_xmpp::ingress::MucInviteLedgerAction::Claimed,
            recorded_at: None,
        },
    };
    let fallback = IngressEffectIntent::PendingDelivery {
        mutation: PendingDeliveryMutation::Transient {
            recipient: invitee.clone(),
            row_id: waddle_xmpp::pending_delivery::PendingRowId::fresh(),
        },
    };
    let recorded = vec![ledger, route("mercutio@example.com"), fallback.clone()];
    let setup = |f: &IngressFixture| {
        vec![
            Step::RecordMessage {
                key: key(1),
                digest: digest(f, "a", "one"),
                envelope: None,
            },
            Step::Reconcile {
                key: key(1),
                planned: recorded.clone(),
                existing_authority: false,
            },
        ]
    };
    let both = vec![route("mercutio@example.com"), fallback.clone()];
    let half = vec![fallback];
    let outcome = equivalent(
        |_| {
            vec![
                Step::RepairInvitation {
                    key: key(1),
                    recorded: recorded.clone(),
                    pending: both.clone(),
                },
                Step::RepairInvitation {
                    key: key(1),
                    recorded: recorded.clone(),
                    pending: half.clone(),
                },
                Step::RepairInvitation {
                    key: key(1),
                    recorded: Vec::new(),
                    pending: half.clone(),
                },
            ]
        },
        setup,
    )
    .await
    .expect("committed");
    assert_eq!(
        outcome[0],
        format!("{both:?}"),
        "a fully pending pair is left to deliver"
    );
    assert_eq!(outcome[1], "[]", "the lone pending half is receipted");
}
