use std::sync::Arc;

use minidom::Element;
use serde_json::Value;
use waddle_ws_test_support::WsXmppClient;
use waddle_xmpp::admin::{NS_ADMIN_AUDIT_EXPORT, NS_ADMIN_AUDIT_LIST, NS_ADMIN_CALLS_LIST};
use waddle_xmpp::ns::STANZAS;
use waddle_xmpp::xep::xep0004::{DataForm, Field, FormType, NS_DATA_FORMS};
use waddle_xmpp::xep::xep0050::Command;

use super::super::{execute, run_command};
use super::{assert_error, operators, successful_command, value, RecordingAdmin, DOMAIN};

const TARGET: &str = "other.example";

async fn query(client: &mut WsXmppClient, node: &str, filters: &[(&str, &str)]) -> Element {
    let mut form = DataForm::new(FormType::Submit).add_field(Field::form_type(node));
    for (key, value) in filters {
        form = form.add_field(Field::text_single(*key, *value));
    }
    run_command(client, TARGET, Command::new(node).with_form(form)).await
}

fn items(command: &Element) -> Vec<&Element> {
    let form = command.get_child("x", NS_DATA_FORMS).expect("results");
    assert_eq!(form.attr("type"), Some("result"));
    assert!(form.get_child("reported", NS_DATA_FORMS).is_some());
    assert!(form.get_child("field", NS_DATA_FORMS).is_none());
    form.children()
        .filter(|e| e.is("item", NS_DATA_FORMS))
        .collect()
}

#[tokio::test]
async fn owner_pages_only_own_records_and_operator_export_is_audited_in_target() {
    let (file, fixture, _) = operators::setup(Arc::new(RecordingAdmin::default())).await;
    fixture.register(TARGET, "owner").await;
    fixture.register(DOMAIN, "owner").await;
    let mut owner = fixture.connect(TARGET, "owner").await;
    let mut home = fixture.connect(DOMAIN, "owner").await;
    let mut alice = fixture.connect(DOMAIN, "alice").await;

    for node in [NS_ADMIN_AUDIT_LIST, NS_ADMIN_AUDIT_EXPORT] {
        assert_error(
            &execute(&mut home, TARGET, node).await,
            "forbidden",
            STANZAS,
        );
        assert_error(
            &execute(&mut alice, TARGET, node).await,
            "forbidden",
            STANZAS,
        );
    }
    for _ in 0..2 {
        successful_command(
            &execute(&mut owner, TARGET, NS_ADMIN_CALLS_LIST).await,
            "completed",
        );
    }
    let filters = [
        ("actor", "owner@other.example"),
        ("event_type", "owner_calls_listed"),
        ("page_size", "1"),
    ];
    let page = successful_command(
        &query(&mut owner, NS_ADMIN_AUDIT_LIST, &filters).await,
        "completed",
    );
    let first = items(&page);
    assert_eq!(first.len(), 1);
    let cursor = value(first[0], "next_cursor");
    assert!(!cursor.is_empty());
    let mut filters = filters.to_vec();
    filters.push(("after_cursor", &cursor));
    let last = successful_command(
        &query(&mut owner, NS_ADMIN_AUDIT_LIST, &filters).await,
        "completed",
    );
    assert_eq!(items(&last).len(), 1);
    assert_ne!(
        value(first[0], "record_id"),
        value(items(&last)[0], "record_id")
    );
    assert!(value(items(&last)[0], "next_cursor").is_empty());

    operators::grant(&file);
    let export = successful_command(
        &query(
            &mut alice,
            NS_ADMIN_AUDIT_EXPORT,
            &[("event_type", "owner_calls_listed")],
        )
        .await,
        "completed",
    );
    assert_eq!(items(&export).len(), 2);
    let exported: Value =
        serde_json::from_str(&value(items(&export)[0], "record_json")).expect("export JSON");
    assert_eq!(exported["record_id"], value(first[0], "record_id"));
    assert_eq!(
        exported["payload"]["actor"]["tenant_owner"]["account"],
        "owner@other.example"
    );

    // A cursor is a position, never a grant to keep reading the tenant.
    let resume = value(items(&export)[0], "next_cursor");
    assert!(!resume.is_empty());
    std::fs::write(file.path(), "[]").expect("revoke grant");
    assert_error(
        &query(
            &mut alice,
            NS_ADMIN_AUDIT_EXPORT,
            &[("after_cursor", &resume)],
        )
        .await,
        "forbidden",
        STANZAS,
    );
    let reads = successful_command(
        &query(
            &mut owner,
            NS_ADMIN_AUDIT_LIST,
            &[("event_type", "operator_audit_exported")],
        )
        .await,
        "completed",
    );
    assert_eq!(items(&reads).len(), 1);
    let audit: Value =
        serde_json::from_str(&value(items(&reads)[0], "payload_json")).expect("payload");
    assert_eq!(
        audit["actor"]["deployment_operator"],
        "a59ac544-75ba-451d-a94a-451db1a5c25b"
    );
    assert_eq!(audit["filters"]["event_type"], "owner_calls_listed");
    let home_page = successful_command(
        &execute(&mut home, DOMAIN, NS_ADMIN_AUDIT_LIST).await,
        "completed",
    );
    assert!(items(&home_page).is_empty());
}

#[tokio::test]
async fn filter_intersection_includes_single_and_multi_subject_records_only() {
    use uuid::Uuid;
    use waddle_broker_core::identity::TenantId;
    use waddle_server::audit_trail::{
        AccountSubject, AuditActor, AuditRecord, AuditResult, AuditTrailError, AuditTrailStore,
        CallAuditEvent, CallParticipant, HostMuteTarget, RoomOccupant, SfuId,
    };
    use waddle_sfu::CallId;
    use waddle_xmpp::xep::xep0421::OccupantId;

    const ROOM: &str = "meeting@muc.other.example";
    let (_, fixture, db) = operators::setup(Arc::new(RecordingAdmin::default())).await;
    fixture.register(TARGET, "owner").await;
    let mut owner = fixture.connect(TARGET, "owner").await;
    let participant = |account: &str, occupant: &str| {
        CallParticipant::Member(AccountSubject {
            account: account.parse().expect("account"),
            tenant: TenantId::parse(TARGET).expect("tenant"),
            room_occupant: Some(RoomOccupant {
                room: ROOM.parse().expect("room"),
                occupant_id: OccupantId::new(occupant),
            }),
        })
    };
    let actor = AuditActor::Participant(participant("host@other.example", "occupant-host"));
    let subject = participant("peer@other.example", "occupant-peer");
    let join = CallAuditEvent::ParticipantJoined {
        actor: actor.clone(),
        subject: subject.clone(),
        media_access: Some(waddle_sfu::MediaAccess::Publisher),
        result: AuditResult::Succeeded,
    };
    let mute = CallAuditEvent::HostMuteAll {
        actor,
        sfu: SfuId::from_uuid(Uuid::new_v4()),
        targets: vec![HostMuteTarget {
            subject,
            tracks: Vec::new(),
        }],
    };
    db.write(move |tx| {
        for (index, at, event) in [
            (1, 99, join.clone()),
            (2, 100, join.clone()),
            (3, 100, mute),
            (4, 101, join),
        ] {
            let record = AuditRecord::for_action(
                Uuid::from_u128(index),
                at,
                CallId::try_new(ROOM).expect("call"),
                None,
                event,
            )?;
            AuditTrailStore::append(tx, &record)?;
        }
        Ok::<_, AuditTrailError>(())
    })
    .await
    .expect("fixture records");

    let filters = [
        ("actor", "host@other.example"),
        ("subject", "occupant-peer"),
        ("from_ms", "100"),
        ("until_ms", "101"),
        ("room", ROOM),
        ("call_id", ROOM),
    ];
    let result = successful_command(
        &query(&mut owner, NS_ADMIN_AUDIT_LIST, &filters).await,
        "completed",
    );
    let records = items(&result);
    assert_eq!(records.len(), 2);
    assert_eq!(value(records[0], "event_type"), "host_mute_all");
    assert_eq!(value(records[1], "event_type"), "participant_joined");
    for (key, excluded) in [
        ("actor", "peer@other.example"),
        ("subject", "occupant-host"),
        ("room", "other@muc.other.example"),
        ("call_id", "another@muc.other.example"),
    ] {
        let page = successful_command(
            &query(&mut owner, NS_ADMIN_AUDIT_LIST, &[(key, excluded)]).await,
            "completed",
        );
        assert!(items(&page).is_empty(), "filter {key}");
    }
}

#[tokio::test]
async fn invalid_requests_and_failed_operator_audits_never_disclose_rows() {
    let (file, fixture, db) = operators::setup(Arc::new(RecordingAdmin::default())).await;
    let mut alice = fixture.connect(DOMAIN, "alice").await;
    operators::grant(&file);
    successful_command(
        &execute(&mut alice, TARGET, NS_ADMIN_CALLS_LIST).await,
        "completed",
    );
    for filters in [
        vec![("page_size", "0")],
        vec![("page_size", "101")],
        vec![("from_ms", "10"), ("until_ms", "10")],
        vec![("after_cursor", "bad")],
        vec![("event_type", "one"), ("event_type", "two")],
        vec![("unrecognized", "anything")],
    ] {
        assert_error(
            &query(&mut alice, NS_ADMIN_AUDIT_EXPORT, &filters).await,
            "bad-request",
            STANZAS,
        );
    }
    db.guard()
        .await
        .expect("db")
        .execute_batch(
            "CREATE TRIGGER fail_operator_audits BEFORE INSERT ON audit_records
         WHEN NEW.event_type IN ('operator_audit_read', 'operator_audit_exported')
         BEGIN SELECT RAISE(ABORT, 'audit write failed'); END;",
        )
        .await
        .expect("block operator audit inserts");
    for node in [NS_ADMIN_AUDIT_LIST, NS_ADMIN_AUDIT_EXPORT] {
        let refused = execute(&mut alice, TARGET, node).await;
        assert_error(&refused, "internal-server-error", STANZAS);
    }
}

#[tokio::test]
async fn moderator_records_are_excluded_and_even_an_empty_operator_page_is_audited() {
    use serde::{Deserialize, Serialize};
    use uuid::Uuid;
    use waddle_server::audit_trail::{
        AuditResult, AuditTrailStore, ModerationActor, ModerationAuditEvent, ModerationAuditRecord,
    };

    #[derive(Deserialize, Serialize)]
    struct Report;
    impl ModerationAuditEvent for Report {
        fn event_type(&self) -> &'static str {
            "space_report"
        }
    }

    let (file, fixture, db) = operators::setup(Arc::new(RecordingAdmin::default())).await;
    fixture.register(TARGET, "owner").await;
    let mut owner = fixture.connect(TARGET, "owner").await;
    let mut alice = fixture.connect(DOMAIN, "alice").await;
    db.write(|tx| {
        AuditTrailStore::append_moderation(
            tx,
            &ModerationAuditRecord {
                record_id: Uuid::new_v4(),
                occurred_at_ms: 123,
                space: "private@spaces.other.example".parse().expect("space"),
                room: None,
                correlation_id: Uuid::new_v4(),
                trace_id: None,
                actor: ModerationActor::Automod,
                subject: None,
                result: AuditResult::Succeeded,
                event: Report,
            },
        )
    })
    .await
    .expect("moderation fixture");
    operators::grant(&file);
    let page = successful_command(
        &execute(&mut alice, TARGET, NS_ADMIN_AUDIT_LIST).await,
        "completed",
    );
    assert!(items(&page).is_empty());
    let page = successful_command(
        &execute(&mut owner, TARGET, NS_ADMIN_AUDIT_LIST).await,
        "completed",
    );
    assert_eq!(items(&page).len(), 1);
    assert_eq!(value(items(&page)[0], "event_type"), "operator_audit_read");
}
