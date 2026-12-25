//! The consolidated tenant baseline schema applies on turso and behaves.

use std::collections::BTreeSet;

use tempfile::TempDir;
use waddle_tenancy::tenant_db::{
    build_template, provision_from_template, TenantDb, TenantDbError, TenantDbOptions,
};
use waddle_tenancy::tenant_params;
use waddle_tenancy::tenant_schema::{TENANT_BASELINE_SQL, TENANT_SCHEMA_VERSION};

/// Every table of the baseline plus `schema_version`. Update deliberately when
/// the baseline changes (and bump `TENANT_SCHEMA_VERSION` and add a migration).
const EXPECTED_TABLES: &[&str] = &[
    "account_last_activity",
    "account_resource_bindings",
    "account_resource_operations",
    "account_session_ending_acks",
    "account_session_ending_replicas",
    "account_session_ending_requests",
    "attachments",
    "audit_records",
    "auth_identities",
    "blocking_list",
    "call_active_notices",
    "call_admission",
    "call_audit_admissions",
    "call_audit_participants",
    "call_revoked_tokens",
    "call_settings_recorded",
    "call_sfu_bindings",
    "call_sfu_providers",
    "call_teardown_outbox",
    "call_waiting_room",
    "channel_space_links",
    "channels",
    "clustering_muc_admin_receipts",
    "clustering_muc_destroy_outbox",
    "clustering_muc_room_affiliations",
    "clustering_muc_room_effects",
    "clustering_muc_room_lifecycles",
    "clustering_muc_rooms",
    "device_auth",
    "dnd_projection",
    "dnd_projection_source_version",
    "entity_caps",
    "extension_bot_rooms",
    "extension_grants",
    "extension_room_observation_receipts",
    "extension_room_observation_work",
    "extension_room_observers",
    "extension_room_publications",
    "extension_room_source_revisions",
    "extension_room_sources",
    "group_dm_archive_boundaries",
    "groupchat_notification_recovery",
    "inbox_entries",
    "inbox_entry_moves",
    "ingress_archive_dispatch",
    "ingress_carbon_receipts",
    "ingress_deliveries",
    "ingress_delivery_receipts",
    "ingress_effect_descendants",
    "ingress_effect_intents",
    "ingress_effect_receipts",
    "ingress_messages",
    "ingress_origin_aliases",
    "ingress_owner_rejections",
    "ingress_protocol_epoch",
    "ingress_send_attempts",
    "ingress_sm_refs",
    "ingress_sm_streams",
    "link_preview_media_refs",
    "mam_archive_sequences",
    "mam_messages",
    "messages",
    "muc_invite_claims",
    "muc_pending_invites",
    "native_users",
    "notification_activity",
    "notification_candidates",
    "notification_outbox",
    "notification_outbox_lineage",
    "notification_settings_projection",
    "notification_settings_projection_source_version",
    "p21_receipt_operation_results",
    "pending_auth",
    "pending_delivery",
    "pending_delivery_sm_promotions",
    "pending_notification_recovery_counter",
    "permission_tuples",
    "private_xml_storage",
    "provider_webhook_deliveries",
    "pubsub_affiliations",
    "pubsub_item_moves",
    "pubsub_items",
    "pubsub_nodes",
    "pubsub_owner_configured",
    "pubsub_push_publications",
    "pubsub_subscriptions",
    "push_banner_marks",
    "push_delivery_attempts",
    "push_devices",
    "push_node_locks",
    "push_nodes",
    "push_owner_locks",
    "push_publication_orders",
    "push_publish_jobs",
    "push_registrations",
    "push_service_vapid_keys",
    "reactions",
    "retired_account_jids",
    "roster_items",
    "roster_versions",
    "s2s_iq_correlation_owners",
    "s2s_iq_correlations",
    "s2s_local_room_seats",
    "s2s_pending_subscriptions",
    "s2s_remote_offline_admissions",
    "s2s_remote_pubsub_subscriptions",
    "s2s_remote_room_occupancies",
    "s2s_remote_room_verdicts",
    "s2s_space_subscriptions",
    "schema_version",
    "sessions",
    "sm_acknowledged_windows",
    "sm_durable_operations",
    "sm_durable_sessions",
    "sm_ingress_appends",
    "sm_revision_authority",
    "sm_revision_generations",
    "sm_revision_operations",
    "sm_sessions",
    "sm_unacked",
    "spaces_metadata",
    "upload_slots",
    "user_avatar_fetch_state",
    "user_avatar_source",
    "users",
    "vcard_storage",
    "visitor_standings",
    "webhook_deliveries",
    "xmpp_auth_codes",
    "xmpp_oauth_grants",
    "xmpp_occupancy_authority",
];

/// Template plus two provisioned tenants, each opened with the version check.
async fn two_tenants(dir: &TempDir) -> (TenantDb, TenantDb) {
    let template = dir.path().join("template.db");
    build_template(&template, TENANT_BASELINE_SQL, TENANT_SCHEMA_VERSION)
        .await
        .expect("build template");
    let opts = TenantDbOptions::default().with_expected_schema_version(TENANT_SCHEMA_VERSION);
    let mut dbs = Vec::new();
    for name in ["a.db", "b.db"] {
        let path = dir.path().join(name);
        provision_from_template(&template, &path)
            .await
            .expect("provision");
        dbs.push(TenantDb::open(&path, opts.clone()).await.expect("open"));
    }
    let b = dbs.pop().expect("b");
    let a = dbs.pop().expect("a");
    (a, b)
}

async fn count(db: &TenantDb, table: &str) -> i64 {
    let rows = db
        .query(format!("SELECT count(*) FROM {table}"), tenant_params![])
        .await
        .expect("count");
    rows[0].i64(0).expect("int")
}

async fn table_names(db: &TenantDb) -> Vec<String> {
    let rows = db
        .query(
            "SELECT name FROM sqlite_master WHERE type = 'table' \
             AND name NOT LIKE 'sqlite_%' AND name NOT LIKE '__turso_internal_%' ORDER BY name",
            tenant_params![],
        )
        .await
        .expect("tables");
    rows.iter()
        .map(|r| r.text(0).expect("name").to_owned())
        .collect()
}

#[tokio::test]
async fn both_tenants_have_exactly_the_expected_tables() {
    let dir = TempDir::new().expect("tmp");
    let (a, b) = two_tenants(&dir).await;
    let expected: Vec<String> = EXPECTED_TABLES.iter().map(|s| (*s).to_owned()).collect();
    let mut sorted = expected.clone();
    sorted.sort();
    assert_eq!(expected, sorted, "EXPECTED_TABLES must be sorted");
    assert_eq!(table_names(&a).await, expected);
    assert_eq!(table_names(&b).await, expected);
}

#[tokio::test]
async fn every_foreign_key_parent_exists() {
    let dir = TempDir::new().expect("tmp");
    let (a, _b) = two_tenants(&dir).await;
    let tables: BTreeSet<String> = table_names(&a).await.into_iter().collect();
    let mut checked = 0;
    for table in &tables {
        let rows = a
            .query(
                format!("PRAGMA foreign_key_list({table})"),
                tenant_params![],
            )
            .await
            .expect("foreign_key_list");
        for row in rows {
            let parent = row.text(2).expect("parent table");
            assert!(
                tables.contains(parent),
                "{table} references missing {parent}"
            );
            checked += 1;
        }
    }
    assert!(checked > 20, "expected many foreign keys, saw {checked}");
}

#[tokio::test]
async fn open_rejects_a_different_schema_version() {
    let dir = TempDir::new().expect("tmp");
    let (a, _b) = two_tenants(&dir).await;
    a.ensure_schema_version(TENANT_SCHEMA_VERSION)
        .await
        .expect("current version");
    let wrong = a.ensure_schema_version(TENANT_SCHEMA_VERSION + 1).await;
    assert!(wrong.is_err());
}

#[tokio::test]
async fn singleton_seed_rows_are_present() {
    let dir = TempDir::new().expect("tmp");
    let (a, _b) = two_tenants(&dir).await;
    assert_eq!(count(&a, "ingress_protocol_epoch").await, 1);
    assert_eq!(count(&a, "pending_notification_recovery_counter").await, 1);
}

#[tokio::test]
async fn representative_inserts_succeed_and_stay_per_tenant() {
    let dir = TempDir::new().expect("tmp");
    let (a, b) = two_tenants(&dir).await;

    a.execute(
        "INSERT INTO mam_messages (id, room_jid, timestamp, from_jid, to_jid, body, archive_seq) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        tenant_params![
            "m1",
            "alice@a.example",
            "2026-01-01T00:00:00Z",
            "bob@a.example/r",
            "alice@a.example",
            "hi",
            1_i64
        ],
    )
    .await
    .expect("mam_messages");
    a.execute(
        "INSERT INTO inbox_entries (user_jid, partner_jid, kind, last_stanza_id, last_updated) \
         VALUES (?1, ?2, 'chat', 's1', 5)",
        tenant_params!["alice@a.example", "bob@a.example"],
    )
    .await
    .expect("inbox_entries");
    a.execute(
        "INSERT INTO sm_sessions (stream_id, user_id, full_jid, inbound_count, outbound_count, \
         last_acked, detached_at_ms, max_resume_duration_ms, carbons_enabled, roster_interested, \
         presence_available, presence_priority) \
         VALUES ('st1', 'alice', 'alice@a.example/r', 0, 0, 0, 0, 1000, 0, 0, 1, 0)",
        tenant_params![],
    )
    .await
    .expect("sm_sessions");
    a.execute(
        "INSERT INTO roster_items (user_jid, contact_jid, name) VALUES (?1, ?2, 'Bob')",
        tenant_params!["alice@a.example", "bob@a.example"],
    )
    .await
    .expect("roster_items");
    a.execute(
        "INSERT INTO pubsub_nodes (owner_jid, node_name, access_model, publish_model, max_items, \
         persist_items, deliver_payloads, notify_retract, notify_delete, send_last_published_item, \
         created_at_ms) VALUES ('alice@a.example', 'n', 'open', 'publishers', 1, 1, 1, 1, 1, \
         'never', 0)",
        tenant_params![],
    )
    .await
    .expect("pubsub_nodes");
    a.execute(
        "INSERT INTO pubsub_items (owner_jid, node_name, item_id, published_at_ms) \
         VALUES ('alice@a.example', 'n', 'i1', 0)",
        tenant_params![],
    )
    .await
    .expect("pubsub_items child of node");
    a.execute(
        "INSERT INTO users (jid, username, xmpp_localpart, created_at, updated_at) \
         VALUES ('alice@a.example', 'alice', 'alice', 'now', 'now')",
        tenant_params![],
    )
    .await
    .expect("users");

    for table in [
        "mam_messages",
        "inbox_entries",
        "sm_sessions",
        "roster_items",
        "pubsub_nodes",
        "pubsub_items",
        "users",
    ] {
        assert_eq!(count(&a, table).await, 1, "{table} in tenant a");
        assert_eq!(count(&b, table).await, 0, "{table} leaked into tenant b");
    }

    // FK cascade: deleting the node removes its items.
    a.execute("DELETE FROM pubsub_nodes", tenant_params![])
        .await
        .expect("delete node");
    assert_eq!(count(&a, "pubsub_items").await, 0);
    // FK violation is rejected.
    let orphan = a
        .execute(
            "INSERT INTO pubsub_items (owner_jid, node_name, item_id, published_at_ms) \
             VALUES ('x', 'y', 'z', 0)",
            tenant_params![],
        )
        .await;
    assert!(
        matches!(orphan, Err(TenantDbError::Constraint(_))),
        "{orphan:?}"
    );
}

#[tokio::test]
async fn raise_abort_triggers_reject_writes() {
    let dir = TempDir::new().expect("tmp");
    let (a, _b) = two_tenants(&dir).await;

    // users.account_id is immutable once set.
    a.execute(
        "INSERT INTO users (jid, username, xmpp_localpart, created_at, updated_at, account_id) \
         VALUES ('u@a.example', 'u', 'u', 'now', 'now', 'acct-1')",
        tenant_params![],
    )
    .await
    .expect("users");
    let changed = a
        .execute(
            "UPDATE users SET account_id = 'acct-2' WHERE jid = 'u@a.example'",
            tenant_params![],
        )
        .await;
    assert!(changed.is_err(), "account_id change must abort");
    let rows = a
        .query("SELECT account_id FROM users", tenant_params![])
        .await
        .expect("read");
    assert_eq!(rows[0].text(0).expect("account_id"), "acct-1");

    // The recovery counter cannot rewind.
    a.execute(
        "UPDATE pending_notification_recovery_counter SET last_ordinal = 5",
        tenant_params![],
    )
    .await
    .expect("advance");
    let rewind = a
        .execute(
            "UPDATE pending_notification_recovery_counter SET last_ordinal = 1",
            tenant_params![],
        )
        .await;
    assert!(rewind.is_err(), "counter rewind must abort");

    // Inserting a pending row allocates the next ordinal, which is then immutable.
    a.execute(
        "INSERT INTO pending_delivery (row_id, recipient_jid, original_receipt_at, payload_kind) \
         VALUES ('r1', 'u@a.example', 1, 'message')",
        tenant_params![],
    )
    .await
    .expect("pending_delivery");
    let rows = a
        .query(
            "SELECT notification_recovery_ordinal FROM pending_delivery WHERE row_id = 'r1'",
            tenant_params![],
        )
        .await
        .expect("ordinal");
    assert_eq!(rows[0].i64(0).expect("ordinal"), 6);
    let mutate = a
        .execute(
            "UPDATE pending_delivery SET notification_recovery_ordinal = 99 WHERE row_id = 'r1'",
            tenant_params![],
        )
        .await;
    assert!(mutate.is_err(), "ordinal change must abort");
}

async fn assert_append_only_audit_records(db: &TenantDb) {
    db.execute(
        "INSERT INTO audit_records (record_id, occurred_at_ms, kind, event_type, room_jid, call_id, payload_json, correlation_id, trace_id) \
         VALUES ('r1', 10, 'call', 'participant_joined', 'room@muc.a.example', 'room@muc.a.example', '{}', 'correlation', NULL)",
        tenant_params![],
    )
    .await
    .expect("append");

    let changed = db
        .execute(
            "UPDATE audit_records SET occurred_at_ms = 20 WHERE record_id = 'r1'",
            tenant_params![],
        )
        .await;
    assert!(changed.is_err(), "audit records are immutable");

    let replaced = db
        .execute(
            "INSERT OR REPLACE INTO audit_records (record_id, occurred_at_ms, kind, event_type, space_jid, payload_json, correlation_id) \
             VALUES ('r1', 20, 'moderation', 'test', 'space@spaces.a.example', '{}', 'other')",
            tenant_params![],
        )
        .await;
    assert!(
        replaced.is_err(),
        "replacement must not bypass immutability"
    );

    let invalid_kind = db
        .execute(
            "INSERT INTO audit_records (record_id, occurred_at_ms, kind, event_type, payload_json, correlation_id) \
             VALUES ('r2', 20, 'other', 'test', '{}', 'correlation')",
            tenant_params![],
        )
        .await;
    assert!(invalid_kind.is_err(), "only known kinds may be persisted");

    let rows = db
        .query(
            "SELECT occurred_at_ms, kind, correlation_id FROM audit_records WHERE record_id = 'r1'",
            tenant_params![],
        )
        .await
        .expect("read original");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].i64(0).expect("time"), 10);
    assert_eq!(rows[0].text(1).expect("kind"), "call");
    assert_eq!(rows[0].text(2).expect("correlation"), "correlation");
}

#[tokio::test]
async fn audit_records_are_immutable_and_per_tenant() {
    let dir = TempDir::new().expect("tmp");
    let (a, b) = two_tenants(&dir).await;
    assert_append_only_audit_records(&a).await;
    assert_eq!(count(&a, "audit_records").await, 1);
    assert_eq!(count(&b, "audit_records").await, 0);
}

#[tokio::test]
async fn audit_records_reject_empty_required_text() {
    let dir = TempDir::new().expect("tmp");
    let (db, _b) = two_tenants(&dir).await;
    let insert = "INSERT INTO audit_records (record_id, occurred_at_ms, kind, event_type, payload_json, correlation_id) \
                  VALUES (?1, 10, 'call', ?2, ?3, ?4)";
    // These fields check SQLite empty strings, which are distinct from NULL.
    for values in [
        ["", "policy_changed", "{}", "correlation"],
        ["r1", "", "{}", "correlation"],
        ["r1", "policy_changed", "", "correlation"],
        ["r1", "policy_changed", "{}", ""],
    ] {
        let rejected = db
            .execute(
                insert,
                tenant_params![values[0], values[1], values[2], values[3]],
            )
            .await;
        assert!(rejected.is_err(), "empty text was accepted: {values:?}");
    }
    assert_eq!(count(&db, "audit_records").await, 0);
}

#[tokio::test]
async fn audit_records_are_scoped_to_calls_or_moderated_spaces() {
    let dir = TempDir::new().expect("tmp");
    let (db, _b) = two_tenants(&dir).await;
    let space = "space@spaces.a.example";
    let call = "call@muc.a.example";
    // A DM report pertains to its reviewing space, with no room.
    let insert = "INSERT INTO audit_records (record_id, occurred_at_ms, kind, event_type, space_jid, call_id, payload_json, correlation_id) \
                  VALUES (?1, 10, ?2, 'test', ?3, ?4, '{}', 'correlation')";
    db.execute(
        insert,
        tenant_params!["r1", "moderation", Some(space), None::<&str>],
    )
    .await
    .expect("moderation without a room");
    db.execute(
        insert,
        tenant_params!["r2", "call", None::<&str>, Some(call)],
    )
    .await
    .expect("call without a room");
    // Tenant-wide call policy changes and audit reads have no individual call.
    db.execute(
        insert,
        tenant_params!["r3", "call", None::<&str>, None::<&str>],
    )
    .await
    .expect("tenant-scoped call audit without a call");

    for (kind, space_jid, call_id) in [
        ("call", Some(space), Some(call)),
        ("call", Some(space), None),
        ("moderation", None, None),
        ("moderation", Some(space), Some(call)),
        ("moderation", None, Some(call)),
    ] {
        let result = db
            .execute(insert, tenant_params!["r4", kind, space_jid, call_id])
            .await;
        assert!(
            result.is_err(),
            "invalid scope accepted: {kind}, {space_jid:?}, {call_id:?}"
        );
    }
    assert_eq!(count(&db, "audit_records").await, 3);
}

#[tokio::test]
async fn call_audit_observations_require_same_tenant_admission_and_one_live_sid() {
    let dir = TempDir::new().expect("tmp");
    let (db, other) = two_tenants(&dir).await;
    db.execute(
        "INSERT INTO call_sfu_providers (provider_id, kind, ws_url, api_key, state, created_at_ms) VALUES ('provider', 'shared', 'wss://sfu.example', 'key', 'accepting', 10)",
        tenant_params![],
    ).await.expect("provider");
    db.execute(
        "INSERT INTO call_sfu_bindings (binding_id, call_id, provider_id, started_at_ms, last_admitted_at_ms) VALUES ('binding', 'room@muc.example', 'provider', 11, 11)",
        tenant_params![],
    ).await.expect("binding");
    let admission = "INSERT INTO call_audit_admissions (binding_id, identity, generation, subject_json, admission_revision) VALUES ('binding', 'visitor@example/a', 'generation', '{}', 11)";
    assert!(
        other.execute(admission, tenant_params![]).await.is_err(),
        "cross-tenant binding cannot authorize a participant"
    );
    db.execute(admission, tenant_params![])
        .await
        .expect("admission");
    let observation = "INSERT INTO call_audit_participants (binding_id, identity, generation, room_sid, participant_sid, event_at_ms, accepted_at_ms, departed) VALUES ('binding', 'visitor@example/a', ?1, 'room-sid', ?2, 20, 21, 0)";
    assert!(
        db.execute(observation, tenant_params!["unadmitted", "sid-a"])
            .await
            .is_err(),
        "unknown generation cannot establish a joined observation"
    );
    db.execute(observation, tenant_params!["generation", "sid-a"])
        .await
        .expect("joined");
    assert!(
        db.execute(observation, tenant_params!["generation", "sid-b"])
            .await
            .is_err(),
        "two joined observations of one identity"
    );
    db.execute(
        "UPDATE call_audit_participants SET departed=1 WHERE participant_sid='sid-a'",
        tenant_params![],
    )
    .await
    .expect("departure");
    db.execute(observation, tenant_params!["generation", "sid-b"])
        .await
        .expect("replacement joins after departure");
    db.execute(
        "UPDATE call_audit_participants SET departed=1 WHERE participant_sid='sid-b'",
        tenant_params![],
    )
    .await
    .expect("replacement departure");
    assert!(
        db.execute(observation, tenant_params!["generation", "sid-a"])
            .await
            .is_err(),
        "a departed SID's tombstone cannot be reinserted"
    );
    assert_eq!(count(&db, "call_audit_participants").await, 2);
    assert_eq!(count(&other, "call_audit_participants").await, 0);
    let pending = "INSERT INTO call_audit_participants (binding_id, identity, generation, room_sid, participant_sid, accepted_at_ms, departed, pending_join, pending_actor_json) VALUES ('binding','visitor@example/a','generation','room-sid',?1,30,?2,1,?3)";
    db.execute(pending, tenant_params!["pending-sid", 0_i64, Some("{}")])
        .await
        .expect("pending admitted observation");
    assert!(db
        .execute(
            pending,
            tenant_params!["invalid-pending", 0_i64, None::<&str>]
        )
        .await
        .is_err());
    assert!(db
        .execute(
            pending,
            tenant_params!["departed-pending", 1_i64, Some("{}")]
        )
        .await
        .is_err());
}

/// The baseline as stamped version 1, before the federated room setting was
/// removed (`git show a57f65485^:server/crates/waddle-tenancy/sql/tenant_baseline.sql`).
const TENANT_BASELINE_V1_SQL: &str = include_str!("fixtures/tenant_baseline_v1.sql");

/// The baseline as stamped version 2, before password-protected rooms added
/// `channels.room_secret_hash` (`git show origin/main:...` at #3289).
const TENANT_BASELINE_V2_SQL: &str = include_str!("fixtures/tenant_baseline_v2.sql");

/// The baseline as stamped version 3, before the move of stranded rows
/// recorded the inbox rows a tenant took (`inbox_entry_moves`).
const TENANT_BASELINE_V3_SQL: &str = include_str!("fixtures/tenant_baseline_v3.sql");

/// The baseline as stamped version 4, before the move of stranded rows
/// recorded the PubSub items a tenant took (`pubsub_item_moves`).
const TENANT_BASELINE_V4_SQL: &str = include_str!("fixtures/tenant_baseline_v4.sql");

/// The baseline as stamped version 5, before durable call bindings.
const TENANT_BASELINE_V5_SQL: &str = include_str!("fixtures/tenant_baseline_v5.sql");

/// The baseline as stamped version 6, before the audit trail.
const TENANT_BASELINE_V6_SQL: &str = include_str!("fixtures/tenant_baseline_v6.sql");

/// The baseline as stamped version 7, before retracted-message suppression
/// and read-clear banner tracking.
const TENANT_BASELINE_V7_SQL: &str = include_str!("fixtures/tenant_baseline_v7.sql");

/// The baseline as stamped version 8, before the recorded call settings.
const TENANT_BASELINE_V8_SQL: &str = include_str!("fixtures/tenant_baseline_v8.sql");

/// The baseline as stamped version 9, before the observer table was rebuilt.
const TENANT_BASELINE_V9_SQL: &str = include_str!("fixtures/tenant_baseline_v9.sql");

/// The baseline as stamped version 10, before configurable dedicated SFU lifetimes.
const TENANT_BASELINE_V10_SQL: &str = include_str!("fixtures/tenant_baseline_v10.sql");

/// The baseline as stamped version 11, before the active call notices.
const TENANT_BASELINE_V11_SQL: &str = include_str!("fixtures/tenant_baseline_v11.sql");

/// Everything a migration must reproduce: each table's columns and foreign
/// keys, and the SQL of every index, trigger and view.
async fn schema_shape(db: &TenantDb) -> Vec<String> {
    let mut shape = Vec::new();
    for table in table_names(db).await {
        for pragma in ["table_info", "foreign_key_list"] {
            let rows = db
                .query(format!("PRAGMA {pragma}({table})"), tenant_params![])
                .await
                .expect("pragma");
            for row in rows {
                let values: Vec<String> = row.values().iter().map(|v| format!("{v:?}")).collect();
                shape.push(format!("{table} {pragma} {}", values.join(" ")));
            }
        }
    }
    let rows = db
        .query(
            "SELECT type, name, tbl_name, sql FROM sqlite_master \
             WHERE type IN ('index', 'trigger', 'view') \
             AND name NOT LIKE 'sqlite_%' AND name NOT LIKE '__turso_internal_%' \
             ORDER BY type, name",
            tenant_params![],
        )
        .await
        .expect("master");
    for row in rows {
        shape.push(format!(
            "{} {} on {}: {:?}",
            row.text(0).expect("type"),
            row.text(1).expect("name"),
            row.text(2).expect("tbl_name"),
            row.value(3),
        ));
    }
    shape
}

/// Build `baseline` as a file stamped `version`, write the `seed` statements
/// into it, and
/// open it at the current version: it must then have a fresh template's
/// tables, columns, foreign keys, indexes and triggers.
async fn migrated_fixture(dir: &TempDir, baseline: &str, version: i64, seed: &[&str]) -> TenantDb {
    let old = dir.path().join(format!("v{version}.db"));
    build_template(&old, baseline, version)
        .await
        .expect("old template");
    {
        let db = TenantDb::open(&old, TenantDbOptions::default())
            .await
            .expect("open old");
        for statement in seed {
            db.execute(*statement, tenant_params![])
                .await
                .expect("old row");
        }
        db.close().await.expect("close old");
    }
    let opts = TenantDbOptions::default().with_expected_schema_version(TENANT_SCHEMA_VERSION);
    let migrated = TenantDb::open(&old, opts).await.expect("migrate");
    let (fresh, _b) = two_tenants(dir).await;
    assert_eq!(schema_shape(&migrated).await, schema_shape(&fresh).await);
    assert_eq!(table_names(&migrated).await, table_names(&fresh).await);
    migrated
}

#[tokio::test]
async fn a_version_one_database_migrates_to_the_current_baseline() {
    let dir = TempDir::new().expect("tmp");
    let migrated = migrated_fixture(
        &dir,
        TENANT_BASELINE_V1_SQL,
        1,
        &["INSERT INTO s2s_federated_spaces \
         (service_jid, node_name, node_created_at_ms, enabled_at_ms) \
         VALUES ('pubsub.example.org', 'space', 1, 2)"],
    )
    .await;
    let path = migrated.path().to_path_buf();
    migrated.close().await.expect("close");

    let opts = TenantDbOptions::default().with_expected_schema_version(TENANT_SCHEMA_VERSION);
    let reopened = TenantDb::open(&path, opts)
        .await
        .expect("reopen is a no-op");
    reopened
        .ensure_schema_version(TENANT_SCHEMA_VERSION)
        .await
        .expect("current version");
    reopened.close().await.expect("close");
}

#[tokio::test]
async fn the_version_one_fixture_still_has_the_removed_objects() {
    assert!(TENANT_BASELINE_V1_SQL.contains("federated INTEGER NOT NULL DEFAULT 0"));
    assert!(TENANT_BASELINE_V1_SQL.contains("CREATE TABLE s2s_federated_spaces"));
}

#[tokio::test]
async fn a_version_two_database_migrates_to_the_current_baseline() {
    let dir = TempDir::new().expect("tmp");
    let migrated = migrated_fixture(
        &dir,
        TENANT_BASELINE_V2_SQL,
        2,
        &["INSERT INTO channels (tenant_id, id, name) VALUES ('t', 'room', 'Room')"],
    )
    .await;
    let rows = migrated
        .query(
            "SELECT room_secret_hash FROM channels WHERE id = 'room'",
            tenant_params![],
        )
        .await
        .expect("secret column");
    assert_eq!(rows.len(), 1, "the existing room survives the migration");
    migrated.close().await.expect("close");
}

/// Migrate `baseline` at `version` with `seed` written into it, and check
/// that `check` (one text row) then reads `expected`.
async fn migrates_keeping(
    baseline: &str,
    version: i64,
    seed: &[&str],
    check: &str,
    expected: &str,
    what: &str,
) {
    let dir = TempDir::new().expect("tmp");
    let migrated = migrated_fixture(&dir, baseline, version, seed).await;
    let rows = migrated
        .query(check, tenant_params![])
        .await
        .expect("check query");
    assert_eq!(
        rows.iter()
            .map(|row| row.text(0).expect("text").to_owned())
            .collect::<Vec<_>>(),
        [expected],
        "{what}"
    );
    migrated.close().await.expect("close");
}

#[tokio::test]
async fn a_version_three_database_migrates_to_the_current_baseline() {
    migrates_keeping(
        TENANT_BASELINE_V3_SQL,
        3,
        &["INSERT INTO inbox_entries (user_jid, partner_jid, kind, last_stanza_id, last_updated) \
         VALUES ('a@b.example', 'c@b.example', 'chat', 's', 1)"],
        "SELECT (SELECT COUNT(*) FROM inbox_entries) || ':' || (SELECT COUNT(*) FROM inbox_entry_moves)",
        "1:0",
        "the inbox survives and no move is recorded",
    )
    .await;
}

#[tokio::test]
async fn a_version_four_database_migrates_to_the_current_baseline() {
    migrates_keeping(
        TENANT_BASELINE_V4_SQL,
        4,
        &[
            "INSERT INTO pubsub_nodes (owner_jid, node_name, access_model, publish_model, \
             max_items, persist_items, deliver_payloads, notify_retract, notify_delete, \
             send_last_published_item, created_at_ms) \
             VALUES ('a@b.example', 'n', 'open', 'publishers', 10, 1, 1, 1, 1, 'never', 1)",
            "INSERT INTO pubsub_items (owner_jid, node_name, item_id, published_at_ms) \
             VALUES ('a@b.example', 'n', 'i', 1)",
        ],
        "SELECT (SELECT COUNT(*) FROM pubsub_items) || ':' || (SELECT COUNT(*) FROM pubsub_item_moves)",
        "1:0",
        "the node's items survive and no move is recorded",
    )
    .await;
}

#[tokio::test]
async fn a_version_five_database_migrates_to_durable_call_bindings() {
    let dir = TempDir::new().expect("tmp");
    let old = dir.path().join("v5.db");
    build_template(&old, TENANT_BASELINE_V5_SQL, 5)
        .await
        .expect("v5 template");
    let old_db = TenantDb::open(&old, TenantDbOptions::default())
        .await
        .expect("v5 database");
    old_db
        .execute(
            "INSERT INTO channels (tenant_id, id, name) VALUES ('t', 'room', 'Room')",
            tenant_params![],
        )
        .await
        .expect("existing v5 data");
    // The v6 outbox target constraint requires a table rebuild: preserve
    // all pre-existing work, including in-progress claim and retry state.
    old_db.execute(
        "INSERT INTO call_teardown_outbox (intent_id,call_id,room_jid,room_sid,action,status,attempt_count,last_error,next_attempt_at_ms,claimed_at_ms,claim_token,created_at_ms,updated_at_ms) VALUES ('legacy','room@muc.example','room@muc.example','room-sid','muji_room_sweep','in-progress',2,'retry',30,40,'claim',10,20)",
        tenant_params![],
    ).await.expect("v5 outbox row");
    let old_values = old_db
        .query(
            "SELECT * FROM call_teardown_outbox WHERE intent_id='legacy'",
            tenant_params![],
        )
        .await
        .expect("read v5 row")
        .remove(0)
        .into_values();
    old_db.close().await.expect("close v5");
    let opts = TenantDbOptions::default().with_expected_schema_version(TENANT_SCHEMA_VERSION);
    let migrated = TenantDb::open(&old, opts).await.expect("migrate v5");
    let (fresh, other) = two_tenants(&dir).await;
    assert_eq!(schema_shape(&migrated).await, schema_shape(&fresh).await);
    assert_eq!(count(&migrated, "channels").await, 1);
    assert_eq!(count(&migrated, "call_sfu_providers").await, 0);
    assert_eq!(count(&migrated, "call_sfu_bindings").await, 0);
    let rebuilt = migrated
        .query(
            "SELECT * FROM call_teardown_outbox WHERE intent_id='legacy'",
            tenant_params![],
        )
        .await
        .expect("rebuilt outbox")
        .remove(0);
    assert_eq!(&rebuilt.values()[..old_values.len()], old_values.as_slice());
    assert_eq!(rebuilt.len(), old_values.len() + 5);
    assert_eq!(
        rebuilt.opt_text(old_values.len()).expect("binding id"),
        None
    );
    assert_eq!(
        rebuilt
            .opt_i64(old_values.len() + 1)
            .expect("admission marker"),
        None
    );
    assert_eq!(
        rebuilt.i64(old_values.len() + 2).expect("retirement cause"),
        0
    );
    assert_eq!(
        rebuilt
            .i64(old_values.len() + 3)
            .expect("authorization cause"),
        0
    );
    migrated.close().await.expect("close migrated");
    fresh.close().await.expect("close fresh");
    other.close().await.expect("close other");
}

#[tokio::test]
async fn room_sweep_without_sid_requires_both_durable_binding_and_admission_fence() {
    let dir = TempDir::new().expect("tmp");
    let (db, _) = two_tenants(&dir).await;
    let insert = "INSERT INTO call_teardown_outbox (intent_id,call_id,room_jid,room_sid,binding_id,expected_admission_ms,action,status,created_at_ms,updated_at_ms) VALUES (?1,'room@muc.example','room@muc.example',?2,?3,?4,'muji_room_sweep','queued',10,10)";
    db.execute(
        insert,
        tenant_params!["legacy", Some("room-sid"), None::<&str>, None::<i64>],
    )
    .await
    .expect("legacy SID sweep");
    db.execute(
        insert,
        tenant_params!["terminal", None::<&str>, Some("binding"), Some(10_i64)],
    )
    .await
    .expect("attributed terminal sweep without SID");
    assert!(db
        .execute(
            insert,
            tenant_params!["missing-binding", None::<&str>, None::<&str>, Some(10_i64)]
        )
        .await
        .is_err());
    assert!(db
        .execute(
            insert,
            tenant_params![
                "missing-admission",
                None::<&str>,
                Some("binding"),
                None::<i64>
            ]
        )
        .await
        .is_err());
    assert_eq!(count(&db, "call_teardown_outbox").await, 2);
}

#[tokio::test]
async fn call_binding_constraints_are_tenant_local_and_preserve_incarnations() {
    let dir = TempDir::new().expect("tmp");
    let (db, other) = two_tenants(&dir).await;
    let provider = "INSERT INTO call_sfu_providers (provider_id, kind, ws_url, api_key, state, created_at_ms, drain_deadline_ms) VALUES (?1, 'shared', ?2, 'key', ?3, 10, ?4)";
    db.execute(
        provider,
        tenant_params!["a", "wss://a.example/", "accepting", None::<i64>],
    )
    .await
    .expect("first active provider");
    let replace_provider = provider.replacen("INSERT INTO", "INSERT OR REPLACE INTO", 1);
    for (id, endpoint, state) in [
        ("a", "wss://replacement.example/", "accepting"),
        ("b", "wss://a.example/", "retired"),
        ("b", "wss://replacement.example/", "accepting"),
    ] {
        assert!(
            db.execute(
                &replace_provider,
                tenant_params![id, endpoint, state, None::<i64>]
            )
            .await
            .is_err(),
            "replacement must not erase a durable provider: {id}, {endpoint}, {state}"
        );
    }
    assert_eq!(count(&db, "call_sfu_providers").await, 1);
    assert!(
        db.execute(
            provider,
            tenant_params!["b", "wss://b.example/", "accepting", None::<i64>]
        )
        .await
        .is_err(),
        "two accepting providers"
    );
    assert!(
        db.execute(
            provider,
            tenant_params!["b", "wss://b.example/", "draining", None::<i64>]
        )
        .await
        .is_err(),
        "drain without deadline"
    );
    db.execute(
        provider,
        tenant_params!["b", "wss://b.example/", "draining", Some(50_i64)],
    )
    .await
    .expect("draining provider");
    assert!(db.execute("UPDATE OR REPLACE call_sfu_providers SET state='accepting', drain_deadline_ms=NULL WHERE provider_id='b'", tenant_params![]).await.is_err(), "replacement update cannot erase the accepting provider");
    assert!(
        db.execute(
            provider,
            tenant_params!["c", "wss://a.example/", "retired", None::<i64>]
        )
        .await
        .is_err(),
        "duplicate provider identity"
    );
    assert!(db.execute(
        "INSERT INTO call_sfu_providers (provider_id, kind, ws_url, api_key, api_secret_file, turn_host, turn_shared_secret_file, state, created_at_ms) VALUES ('c', 'dedicated', 'wss://a.example/', 'dedicated-key', 'api-file', 'turn.example', 'turn-file', 'retired', 10)",
        tenant_params![]
    ).await.is_err(), "the same physical endpoint cannot be both shared and dedicated");

    let binding = "INSERT INTO call_sfu_bindings (binding_id, call_id, provider_id, started_at_ms, last_admitted_at_ms) VALUES (?1, 'room@muc.example', ?2, 10, 10)";
    db.execute(binding, tenant_params!["first", "a"])
        .await
        .expect("call binding");
    db.execute(
        "UPDATE call_sfu_bindings SET last_admitted_at_ms=11 WHERE binding_id='first'",
        tenant_params![],
    )
    .await
    .expect("admission marker advances");
    assert!(
        db.execute(
            "UPDATE call_sfu_bindings SET last_admitted_at_ms=10 WHERE binding_id='first'",
            tenant_params![]
        )
        .await
        .is_err(),
        "admission marker cannot rewind"
    );
    let replace_binding = binding.replacen("INSERT INTO", "INSERT OR REPLACE INTO", 1);
    for (id, provider_id) in [("first", "b"), ("second", "b")] {
        assert!(
            db.execute(&replace_binding, tenant_params![id, provider_id])
                .await
                .is_err(),
            "replacement must not erase an active incarnation: {id}"
        );
    }
    assert!(
        db.execute(binding, tenant_params!["second", "b"])
            .await
            .is_err(),
        "two active incarnations"
    );
    assert!(
        db.execute(
            "UPDATE call_sfu_bindings SET provider_id='b' WHERE binding_id='first'",
            tenant_params![]
        )
        .await
        .is_err(),
        "an active binding must not move"
    );
    assert!(
        db.execute(
            "UPDATE call_sfu_bindings SET ended_at_ms=20 WHERE binding_id='first'",
            tenant_params![]
        )
        .await
        .is_err(),
        "end missing reason"
    );
    db.execute("UPDATE call_sfu_bindings SET ended_at_ms=20, end_reason='completed' WHERE binding_id='first'", tenant_params![]).await.expect("valid end");
    assert!(
        db.execute(&replace_binding, tenant_params!["first", "b"])
            .await
            .is_err(),
        "replacement must not rewrite a terminal incarnation"
    );
    assert!(
        db.execute(
            "UPDATE call_sfu_bindings SET end_reason='sfu_failed' WHERE binding_id='first'",
            tenant_params![]
        )
        .await
        .is_err(),
        "terminal record is immutable"
    );
    db.execute(binding, tenant_params!["second", "b"])
        .await
        .expect("room name reused");
    db.execute(
        "UPDATE call_sfu_bindings SET observed_room_sid='second-room' WHERE binding_id='second'",
        tenant_params![],
    )
    .await
    .expect("observe room");
    assert!(
        db.execute(
            "UPDATE call_sfu_bindings SET observed_room_sid='stale-room' WHERE binding_id='second'",
            tenant_params![]
        )
        .await
        .is_err(),
        "the room SID proof cannot be overwritten"
    );
    db.execute(
        "UPDATE call_sfu_bindings SET termination_requested_at_ms=50, termination_cause='sfu_drained' WHERE binding_id='second'",
        tenant_params![],
    )
    .await
    .expect("request drain");
    assert!(db.execute("UPDATE call_sfu_bindings SET termination_requested_at_ms=NULL WHERE binding_id='second'", tenant_params![]).await.is_err(), "a committed drain fence cannot be removed");
    assert!(
        db.execute(
            "UPDATE call_sfu_bindings SET termination_requested_at_ms=51 WHERE binding_id='second'",
            tenant_params![]
        )
        .await
        .is_err(),
        "a committed drain fence cannot be moved"
    );
    assert!(db.execute("UPDATE call_sfu_bindings SET ended_at_ms=51, end_reason='completed' WHERE binding_id='second'", tenant_params![]).await.is_err(), "drain terminal reason is fixed");
    db.execute("UPDATE call_sfu_bindings SET ended_at_ms=51, end_reason='sfu_drained' WHERE binding_id='second'", tenant_params![]).await.expect("confirm drain");
    assert_eq!(count(&db, "call_sfu_bindings").await, 2);
    assert_eq!(count(&other, "call_sfu_providers").await, 0);
    assert_eq!(count(&other, "call_sfu_bindings").await, 0);
}

#[tokio::test]
async fn a_version_six_database_migrates_to_the_append_only_audit_schema() {
    let dir = TempDir::new().expect("tmp");
    let old = dir.path().join("v6.db");
    build_template(&old, TENANT_BASELINE_V6_SQL, 6)
        .await
        .expect("v6 template");
    let v6 = TenantDb::open(
        &old,
        TenantDbOptions::default().with_expected_schema_version(6),
    )
    .await
    .expect("open v6");
    v6.execute(
        "INSERT INTO channels (tenant_id, id, name) VALUES ('t', 'room', 'Room')",
        tenant_params![],
    )
    .await
    .expect("existing room");
    v6.execute(
        "INSERT INTO call_teardown_outbox (intent_id,call_id,identity,participant_sid,action,status,created_at_ms,updated_at_ms) VALUES ('legacy-retirement','room@muc.example','alice@example/device','old-sid','retire_displaced_participant','queued',10,20)",
        tenant_params![],
    ).await.expect("historical retirement");
    let before = v6
        .query(
            "SELECT * FROM call_teardown_outbox WHERE intent_id='legacy-retirement'",
            tenant_params![],
        )
        .await
        .expect("historical row")
        .remove(0)
        .into_values();
    v6.close().await.expect("close v6");

    let migrated = TenantDb::open(
        &old,
        TenantDbOptions::default().with_expected_schema_version(TENANT_SCHEMA_VERSION),
    )
    .await
    .expect("migrate v6");
    let (fresh, _b) = two_tenants(&dir).await;
    assert_eq!(schema_shape(&migrated).await, schema_shape(&fresh).await);
    assert_eq!(count(&migrated, "channels").await, 1);
    assert_eq!(count(&migrated, "audit_records").await, 0);
    let migrated_retirement = migrated
        .query(
            "SELECT * FROM call_teardown_outbox WHERE intent_id='legacy-retirement'",
            tenant_params![],
        )
        .await
        .expect("migrated retirement")
        .remove(0);
    assert_eq!(
        &migrated_retirement.values()[..before.len()],
        before.as_slice()
    );
    assert_eq!(migrated_retirement.len(), before.len() + 3);
    assert_eq!(
        migrated_retirement
            .i64(before.len())
            .expect("retirement cause"),
        0
    );
    assert_eq!(
        migrated_retirement
            .i64(before.len() + 1)
            .expect("legacy authorization cause"),
        0
    );
    let insert = "INSERT INTO call_teardown_outbox (intent_id,call_id,identity,participant_sid,action,status,created_at_ms,updated_at_ms,retirement_cause) VALUES (?1,'room@muc.example','alice@example/device','new-sid',?2,'queued',20,30,?3)";
    migrated
        .execute(
            insert,
            tenant_params!["new-retirement", "retire_displaced_participant", 2_i64],
        )
        .await
        .expect("voluntary retirement");
    assert!(migrated
        .execute(
            insert,
            tenant_params!["invalid-action", "remove_participant", 1_i64]
        )
        .await
        .is_err());
    assert!(migrated
        .execute(
            insert,
            tenant_params!["invalid-value", "retire_displaced_participant", 3_i64]
        )
        .await
        .is_err());
    let cause_insert = "INSERT INTO call_teardown_outbox (intent_id,call_id,identity,participant_sid,room_jid,action,status,created_at_ms,updated_at_ms,authorization_cause) VALUES (?1,'room@muc.example','alice@example/device',NULL,?2,?3,'queued',20,30,?4)";
    migrated
        .execute(
            cause_insert,
            tenant_params!["moderator", None::<&str>, "remove_participant", 2_i64],
        )
        .await
        .expect("explicit moderation");
    migrated
        .execute(
            cause_insert,
            tenant_params![
                "voice",
                Some("room@muc.example"),
                "recheck_muc_authorization",
                1_i64
            ],
        )
        .await
        .expect("voice recheck");
    assert!(migrated
        .execute(
            cause_insert,
            tenant_params!["invalid-cause", None::<&str>, "remove_participant", 1_i64]
        )
        .await
        .is_err());
    assert!(migrated
        .execute(
            cause_insert,
            tenant_params![
                "invalid-recheck",
                Some("room@muc.example"),
                "recheck_muc_authorization",
                5_i64
            ]
        )
        .await
        .is_err());
    assert_append_only_audit_records(&migrated).await;
    migrated.close().await.expect("close");
}

#[tokio::test]
async fn a_version_eight_database_gains_the_recorded_call_settings_and_keeps_its_audit_trail() {
    let dir = TempDir::new().expect("tmp");
    let migrated = migrated_fixture(
        &dir,
        TENANT_BASELINE_V8_SQL,
        8,
        &["INSERT INTO audit_records \
         (record_id, occurred_at_ms, kind, event_type, payload_json, correlation_id) \
         VALUES ('r1', 10, 'call', 'e', '{}', 'c1')"],
    )
    .await;
    assert_eq!(count(&migrated, "audit_records").await, 1);
    assert_eq!(count(&migrated, "call_settings_recorded").await, 0);
    migrated
        .execute(
            "INSERT INTO call_settings_recorded (singleton, settings_json, recorded_at_ms) \
             VALUES (1, '{}', 1)",
            tenant_params![],
        )
        .await
        .expect("the one row");
    let second = migrated
        .execute(
            "INSERT INTO call_settings_recorded (singleton, settings_json, recorded_at_ms) \
             VALUES (2, '{}', 1)",
            tenant_params![],
        )
        .await;
    assert!(second.is_err(), "one row per tenant database");
    migrated.close().await.expect("close");
}

#[tokio::test]
async fn a_version_nine_database_with_plugin_keyed_observers_gets_tenant_keyed_ones() {
    let dir = TempDir::new().expect("tmp");
    let migrated = migrated_fixture(
        &dir,
        TENANT_BASELINE_V9_SQL,
        9,
        &[
            "DROP TABLE extension_room_observers",
            "CREATE TABLE extension_room_observers (plugin_id TEXT PRIMARY KEY, \
             generation BIGINT NOT NULL, identity TEXT NOT NULL, \
             scope_json TEXT NOT NULL, max_concurrent BIGINT NOT NULL)",
            "INSERT INTO extension_room_observers \
             (plugin_id, generation, identity, scope_json, max_concurrent) \
             VALUES ('p', 1, 'i', '{}', 1)",
        ],
    )
    .await;
    assert_eq!(count(&migrated, "extension_room_observers").await, 0);
    let upsert = "INSERT INTO extension_room_observers \
                  (muc_domain, plugin_id, generation, identity, scope_json, max_concurrent) \
                  VALUES ('muc.a.test', 'p', 1, 'i', '{}', 1) \
                  ON CONFLICT (muc_domain, plugin_id) DO NOTHING";
    for _ in 0..2 {
        migrated
            .execute(upsert, tenant_params![])
            .await
            .expect("the observer upsert");
    }
    assert_eq!(count(&migrated, "extension_room_observers").await, 1);
    migrated.close().await.expect("close");
}

const INSERT_NOTICE_PROVIDER: &str =
    "INSERT INTO call_sfu_providers (provider_id, kind, ws_url, api_key, state, created_at_ms) \
     VALUES ('provider', 'shared', 'wss://sfu.example', 'key', 'accepting', 10)";
const INSERT_NOTICE_BINDING: &str =
    "INSERT INTO call_sfu_bindings (binding_id, call_id, provider_id, started_at_ms, last_admitted_at_ms) \
     VALUES ('binding', 'room@muc.example', 'provider', 11, 11)";
const INSERT_ACTIVE_NOTICE: &str =
    "INSERT INTO call_active_notices (binding_id, code, notice_json) VALUES ('binding', ?1, ?2) \
     ON CONFLICT (binding_id, code) DO UPDATE SET notice_json = excluded.notice_json";

#[tokio::test]
async fn owner_end_migration_preserves_admissions_notices_and_existing_drains() {
    let dir = TempDir::new().expect("tmp");
    let path = dir.path().join("owner-ends.db");
    build_template(&path, TENANT_BASELINE_V11_SQL, 11)
        .await
        .expect("v11 template");
    let db = TenantDb::open(
        &path,
        TenantDbOptions::default().with_expected_schema_version(12),
    )
    .await
    .expect("open v12");
    for sql in [
        INSERT_NOTICE_PROVIDER,
        INSERT_NOTICE_BINDING,
        "INSERT INTO call_sfu_bindings (binding_id, call_id, provider_id, started_at_ms, last_admitted_at_ms, termination_requested_at_ms) VALUES ('pending-drain', 'other@muc.example', 'provider', 11, 11, 20)",
        "INSERT INTO call_audit_admissions (binding_id, identity, generation, subject_json, admission_revision) VALUES ('binding', 'alice@example/web', '', '{}', 11)",
        "INSERT INTO call_audit_participants (binding_id, identity, generation, room_sid, participant_sid, accepted_at_ms, departed) VALUES ('binding', 'alice@example/web', '', 'room', 'participant', 11, 0)",
        "INSERT INTO call_active_notices (binding_id, code, notice_json) VALUES ('binding', 'test-notice', '{}')",
    ] {
        db.execute(sql, tenant_params![]).await.expect("seed v12");
    }
    db.close().await.expect("close v12");

    let db = TenantDb::open(
        &path,
        TenantDbOptions::default().with_expected_schema_version(TENANT_SCHEMA_VERSION),
    )
    .await
    .expect("open current schema");
    for table in [
        "call_audit_admissions",
        "call_audit_participants",
        "call_active_notices",
    ] {
        assert_eq!(count(&db, table).await, 1, "{table}");
    }
    let rows = db
        .query(
            "SELECT termination_cause FROM call_sfu_bindings WHERE binding_id='pending-drain'",
            tenant_params![],
        )
        .await
        .expect("read migrated drain");
    assert_eq!(rows[0].text(0).expect("drain cause"), "sfu_drained");
    assert_eq!(
        db.execute(
            "UPDATE call_sfu_bindings SET termination_requested_at_ms=30, termination_cause='tenant_owner', termination_actor_json='{}' WHERE binding_id='binding'",
            tenant_params![],
        )
        .await
        .expect("fence owner termination"),
        1
    );
    for sql in [
        "UPDATE call_sfu_bindings SET termination_actor_json='{\"different\":true}' WHERE binding_id='binding'",
        "UPDATE call_sfu_bindings SET ended_at_ms=31, end_reason='sfu_drained' WHERE binding_id='binding'",
    ] {
        assert!(db.execute(sql, tenant_params![]).await.is_err(), "{sql}");
    }
    db.execute(
        "UPDATE call_sfu_bindings SET ended_at_ms=31, end_reason='tenant_owner' WHERE binding_id='binding'",
        tenant_params![],
    )
    .await
    .expect("confirm owner termination");
    assert_eq!(count(&db, "call_active_notices").await, 0);
    db.close().await.expect("close");
}

#[tokio::test]
async fn owner_end_migration_keeps_revoked_tokens_of_live_calls() {
    let dir = TempDir::new().expect("tmp");
    let path = dir.path().join("v13-revoked.db");
    build_template(&path, TENANT_BASELINE_V11_SQL, 11)
        .await
        .expect("v11 template");
    let v13 = TenantDb::open(
        &path,
        TenantDbOptions::default().with_expected_schema_version(13),
    )
    .await
    .expect("open v13");
    let hash = "ab".repeat(32);
    for sql in [INSERT_NOTICE_PROVIDER, INSERT_NOTICE_BINDING] {
        v13.execute(sql, tenant_params![]).await.expect("seed v13");
    }
    v13.execute(
        "INSERT INTO call_revoked_tokens (binding_id, identity, jti_hash) VALUES ('binding', 'alice@example/web', ?1)",
        tenant_params![hash.as_str()],
    )
    .await
    .expect("revoked token on a live call");
    v13.close().await.expect("close v13");

    let db = TenantDb::open(
        &path,
        TenantDbOptions::default().with_expected_schema_version(TENANT_SCHEMA_VERSION),
    )
    .await
    .expect("migrate v13 to the current schema");
    let (fresh, _) = two_tenants(&dir).await;
    assert_eq!(schema_shape(&db).await, schema_shape(&fresh).await);
    assert_eq!(count(&db, "call_revoked_tokens").await, 1);
    db.execute(
        "UPDATE call_sfu_bindings SET ended_at_ms=31, end_reason='sfu_drained' WHERE binding_id='binding'",
        tenant_params![],
    )
    .await
    .expect("end the call");
    assert_eq!(
        count(&db, "call_revoked_tokens").await,
        0,
        "ending the call clears its revoked tokens"
    );
    assert!(db
        .execute(
            "INSERT INTO call_revoked_tokens (binding_id, identity, jti_hash) VALUES ('binding', 'bob@example/web', ?1)",
            tenant_params![hash.as_str()],
        )
        .await
        .is_err());
    db.close().await.expect("close");
}

#[tokio::test]
async fn operator_end_migration_preserves_the_first_admin_and_direct_notice_recipients() {
    let dir = TempDir::new().expect("tmp");
    let path = dir.path().join("v14.db");
    build_template(&path, TENANT_BASELINE_V11_SQL, 11)
        .await
        .expect("v11 template");
    let v14 = TenantDb::open(
        &path,
        TenantDbOptions::default().with_expected_schema_version(14),
    )
    .await
    .expect("open v14");
    for sql in [
        INSERT_NOTICE_PROVIDER,
        "INSERT INTO call_sfu_bindings (binding_id, call_id, provider_id, started_at_ms, last_admitted_at_ms)
           VALUES ('binding', 'bob@example::call', 'provider', 11, 11)",
        r#"INSERT INTO call_sfu_bindings (binding_id, call_id, provider_id, started_at_ms, last_admitted_at_ms,
             termination_requested_at_ms, termination_cause, termination_actor_json, owner_end_recipients_json)
           VALUES ('pending', 'alice@example::call', 'provider', 11, 11, 20, 'tenant_owner', '{"account":"owner@example","tenant":"example","room_occupant":null}', '["alice@example/web"]')"#,
    ] {
        v14.execute(sql, tenant_params![]).await.expect("seed v14");
    }
    v14.close().await.expect("close v14");

    let db = TenantDb::open(
        &path,
        TenantDbOptions::default().with_expected_schema_version(TENANT_SCHEMA_VERSION),
    )
    .await
    .expect("migrate owner requests");
    let pending = db
        .query(
            "SELECT termination_cause, termination_actor_json, owner_end_recipients_json \
             FROM call_sfu_bindings WHERE binding_id='pending'",
            tenant_params![],
        )
        .await
        .expect("retained owner request");
    assert_eq!(pending[0].text(0).expect("cause"), "tenant_owner");
    assert_eq!(
        pending[0].text(1).expect("owner"),
        r#"{"account":"owner@example","tenant":"example","room_occupant":null}"#
    );
    assert_eq!(
        pending[0].text(2).expect("devices"),
        r#"["alice@example/web"]"#
    );

    for sql in [
        "UPDATE call_sfu_bindings SET termination_requested_at_ms=20, termination_cause='deployment_operator' WHERE binding_id='binding'",
        "UPDATE call_sfu_bindings SET ended_at_ms=20, end_reason='deployment_operator' WHERE binding_id='binding'",
    ] {
        assert!(db.execute(sql, tenant_params![]).await.is_err(), "{sql}");
    }
    let request = r#"UPDATE call_sfu_bindings SET termination_requested_at_ms=20,
        termination_cause='deployment_operator', termination_actor_json='"a1047ad6-16aa-42c5-a67b-8d98e294d7ce"',
        owner_end_recipients_json='["bob@example/web"]' WHERE binding_id=?1"#;
    assert!(db
        .execute(request, tenant_params!["pending"])
        .await
        .is_err());
    db.execute(request, tenant_params!["binding"])
        .await
        .expect("operator request");
    for sql in [
        "UPDATE call_sfu_bindings SET termination_actor_json='{}' WHERE binding_id='binding'",
        "UPDATE call_sfu_bindings SET owner_end_recipients_json=NULL WHERE binding_id='binding'",
        "UPDATE call_sfu_bindings SET ended_at_ms=21, end_reason='tenant_owner', owner_end_recipients_json=NULL WHERE binding_id='binding'",
    ] {
        assert!(db.execute(sql, tenant_params![]).await.is_err(), "{sql}");
    }
    db.execute(
        "UPDATE call_sfu_bindings SET ended_at_ms=21, end_reason='deployment_operator', \
         owner_end_recipients_json=NULL WHERE binding_id='binding'",
        tenant_params![],
    )
    .await
    .expect("finish operator request");
    db.close().await.expect("close");
}

#[tokio::test]
async fn a_version_eleven_database_gains_active_call_notices_and_keeps_bindings() {
    let dir = TempDir::new().expect("tmp");
    let migrated = migrated_fixture(
        &dir,
        TENANT_BASELINE_V11_SQL,
        11,
        &[INSERT_NOTICE_PROVIDER, INSERT_NOTICE_BINDING],
    )
    .await;
    assert_eq!(count(&migrated, "call_sfu_bindings").await, 1);
    assert_eq!(count(&migrated, "call_active_notices").await, 0);
    migrated
        .execute(INSERT_ACTIVE_NOTICE, tenant_params!["test", "{}"])
        .await
        .expect("active binding can carry a notice after migration");
    assert_eq!(count(&migrated, "call_active_notices").await, 1);
    migrated.close().await.expect("close");
}

#[tokio::test]
async fn active_call_notices_belong_only_to_a_live_binding_in_the_owning_tenant() {
    let dir = TempDir::new().expect("tmp");
    let (db, other) = two_tenants(&dir).await;
    db.execute(INSERT_NOTICE_PROVIDER, tenant_params![])
        .await
        .expect("provider");
    db.execute(INSERT_NOTICE_BINDING, tenant_params![])
        .await
        .expect("binding");
    assert!(other
        .execute(INSERT_ACTIVE_NOTICE, tenant_params!["test", "{}"])
        .await
        .is_err());
    for (code, payload) in [("one", "{}"), ("two", "{}"), ("one", "{\"updated\":true}")] {
        db.execute(INSERT_ACTIVE_NOTICE, tenant_params![code, payload])
            .await
            .expect("insert or update active notice");
    }
    assert_eq!(count(&db, "call_active_notices").await, 2);
    let rows = db
        .query(
            "SELECT notice_json FROM call_active_notices WHERE code='one'",
            tenant_params![],
        )
        .await
        .expect("updated notice");
    assert_eq!(rows[0].text(0).expect("JSON"), "{\"updated\":true}");

    db.execute(
        "UPDATE call_sfu_bindings SET last_admitted_at_ms=12 WHERE binding_id='binding'",
        tenant_params![],
    )
    .await
    .expect("admit a participant");
    assert_eq!(count(&db, "call_active_notices").await, 2);
    db.execute(
        "UPDATE call_sfu_bindings SET ended_at_ms=20, end_reason='completed' WHERE binding_id='binding'",
        tenant_params![],
    )
    .await
    .expect("end call");
    assert_eq!(count(&db, "call_active_notices").await, 0);
    assert!(db
        .execute(INSERT_ACTIVE_NOTICE, tenant_params!["one", "{}"])
        .await
        .is_err());

    db.execute(
        "INSERT INTO call_sfu_bindings (binding_id, call_id, provider_id, started_at_ms, last_admitted_at_ms) \
         VALUES ('replacement', 'room@muc.example', 'provider', 21, 21)",
        tenant_params![],
    )
    .await
    .expect("new incarnation of the same room");
    assert_eq!(count(&db, "call_active_notices").await, 0);
    db.execute(
        "INSERT INTO call_active_notices (binding_id, code, notice_json) VALUES ('replacement', 'one', '{}')",
        tenant_params![],
    )
    .await
    .expect("replacement notice");
    assert!(db
        .execute(
            "UPDATE call_active_notices SET binding_id='binding' WHERE binding_id='replacement'",
            tenant_params![],
        )
        .await
        .is_err());
    assert_eq!(count(&other, "call_active_notices").await, 0);
}

#[tokio::test]
async fn a_version_twelve_database_migrates_to_per_binding_revoked_tokens() {
    let dir = TempDir::new().expect("tmp");
    let old = dir.path().join("v12.db");
    build_template(&old, TENANT_BASELINE_V11_SQL, 11)
        .await
        .expect("v11 template");
    let v12 = TenantDb::open(
        &old,
        TenantDbOptions::default().with_expected_schema_version(12),
    )
    .await
    .expect("v12 database");
    for statement in [
        "INSERT INTO call_sfu_providers (provider_id, kind, ws_url, api_key, state, created_at_ms) VALUES ('sfu', 'shared', 'wss://sfu.example/', 'key', 'accepting', 1)",
        "INSERT INTO call_sfu_bindings (binding_id, call_id, provider_id, started_at_ms, last_admitted_at_ms) VALUES ('call', 'room@muc.example', 'sfu', 2, 2)",
        "INSERT INTO call_teardown_outbox (intent_id, call_id, binding_id, identity, participant_sid, action, status, created_at_ms, updated_at_ms, authorization_cause) VALUES ('removal', 'room@muc.example', 'call', 'alice@example.com/web', 'PA_old', 'remove_participant', 'queued', 2, 2, 3)",
    ] {
        v12.execute(statement, tenant_params![])
            .await
            .expect("existing call");
    }
    v12.close().await.expect("close v12");

    let v13 = TenantDb::open(
        &old,
        TenantDbOptions::default().with_expected_schema_version(TENANT_SCHEMA_VERSION),
    )
    .await
    .expect("migrate v12 to the current schema");
    let (fresh, _) = two_tenants(&dir).await;
    assert_eq!(schema_shape(&v13).await, schema_shape(&fresh).await);
    let rows = v13
        .query(
            "SELECT observed_revocation FROM call_teardown_outbox WHERE intent_id = 'removal'",
            tenant_params![],
        )
        .await
        .expect("migrated removal");
    assert_eq!(rows[0].i64(0).expect("provenance flag"), 0);
    assert!(v13
        .execute(
            "UPDATE call_teardown_outbox SET observed_revocation = 1, participant_sid = NULL WHERE intent_id = 'removal'",
            tenant_params![],
        )
        .await
        .is_err(), "observed revocations require an exact participant SID");
    let insert = "INSERT INTO call_revoked_tokens (binding_id, identity, jti_hash) VALUES ('call', 'alice@example.com/web', ?)";
    let hash = "a2".repeat(32);
    v13.execute(insert, tenant_params![hash.as_str()])
        .await
        .expect("record revocation for existing call");
    assert!(v13
        .execute(insert, tenant_params![hash.as_str()])
        .await
        .is_err());
    assert!(v13
        .execute(insert, tenant_params!["raw-unhashed-jti"])
        .await
        .is_err());
    v13.execute(
        "UPDATE call_sfu_bindings SET ended_at_ms=3, end_reason='completed' WHERE binding_id='call'",
        tenant_params![],
    )
    .await
    .expect("end call");
    assert_eq!(count(&v13, "call_revoked_tokens").await, 0);
    assert!(v13.execute(insert, tenant_params![hash]).await.is_err());
}

#[tokio::test]
async fn a_version_ten_database_migrates_to_configurable_dedicated_sfu_lifetimes() {
    let dir = TempDir::new().expect("tmp");
    let migrated = migrated_fixture(
        &dir,
        TENANT_BASELINE_V10_SQL,
        10,
        &[
            "INSERT INTO call_sfu_providers (provider_id, kind, ws_url, api_key, api_secret_file, turn_host, turn_shared_secret_file, state, created_at_ms, drain_deadline_ms) VALUES ('dedicated', 'dedicated', 'wss://sfu.example/', 'key', 'api-file', 'turn.example', 'turn-file', 'draining', 10, 50)",
            "INSERT INTO call_sfu_bindings (binding_id, call_id, provider_id, started_at_ms, last_admitted_at_ms) VALUES ('binding', 'room@muc.example', 'dedicated', 11, 11)",
            "INSERT INTO call_sfu_providers (provider_id, kind, ws_url, api_key, state, created_at_ms) VALUES ('shared', 'shared', 'wss://shared.example/', 'key', 'accepting', 20)",
        ],
    )
    .await;
    let rows = migrated
        .query(
            "SELECT token_ttl_seconds, turn_ttl_seconds FROM call_sfu_providers ORDER BY provider_id",
            tenant_params![],
        )
        .await
        .expect("lifetimes");
    assert_eq!(rows.len(), 2);
    for row in rows {
        assert_eq!(row.opt_i64(0).expect("token lifetime"), None);
        assert_eq!(row.opt_i64(1).expect("TURN lifetime"), None);
    }
    let bindings = migrated
        .query(
            "SELECT provider_id FROM call_sfu_bindings WHERE binding_id='binding'",
            tenant_params![],
        )
        .await
        .expect("binding");
    assert_eq!(bindings[0].text(0).expect("owner"), "dedicated");

    let update = "UPDATE call_sfu_providers SET token_ttl_seconds=?1, turn_ttl_seconds=?2 WHERE provider_id=?3";
    for (token, turn, provider) in [
        (29, 3600, "dedicated"),
        (3601, 3600, "dedicated"),
        (600, 0, "dedicated"),
        (600, 86401, "dedicated"),
        (600, 3600, "shared"),
    ] {
        assert!(
            migrated
                .execute(
                    update,
                    tenant_params![i64::from(token), i64::from(turn), provider]
                )
                .await
                .is_err(),
            "{provider} accepted token TTL {token} and TURN TTL {turn}"
        );
    }
    for (token, turn) in [(30, 1), (3600, 86400)] {
        migrated
            .execute(
                update,
                tenant_params![i64::from(token), i64::from(turn), "dedicated"],
            )
            .await
            .expect("valid lifetimes");
    }
    migrated.close().await.expect("close");
}

#[tokio::test]
async fn failed_audit_migration_leaves_version_six_unchanged() {
    let dir = TempDir::new().expect("tmp");
    let old = dir.path().join("v6.db");
    build_template(&old, TENANT_BASELINE_V6_SQL, 6)
        .await
        .expect("v6 template");
    let v6 = TenantDb::open(
        &old,
        TenantDbOptions::default().with_expected_schema_version(6),
    )
    .await
    .expect("open v6");
    // A conflicting index causes the migration to fail after creating its table.
    v6.execute(
        "CREATE INDEX idx_audit_records_kind_time ON channels(id)",
        tenant_params![],
    )
    .await
    .expect("conflicting index");
    let before = schema_shape(&v6).await;
    v6.close().await.expect("close v6");

    let failed = TenantDb::open(
        &old,
        TenantDbOptions::default().with_expected_schema_version(TENANT_SCHEMA_VERSION),
    )
    .await;
    assert!(failed.is_err());
    let reopened = TenantDb::open(
        &old,
        TenantDbOptions::default().with_expected_schema_version(6),
    )
    .await
    .expect("rollback preserved v6");
    assert_eq!(schema_shape(&reopened).await, before);
    assert!(!table_names(&reopened)
        .await
        .contains(&"audit_records".to_owned()));
    reopened.close().await.expect("close");
}

#[tokio::test]
async fn a_version_seven_database_migrates_to_retracted_suppression_and_banner_tracking() {
    let dir = TempDir::new().expect("tmp");
    let migrated = migrated_fixture(
        &dir,
        TENANT_BASELINE_V7_SQL,
        7,
        &[
            "INSERT INTO notification_candidates (recipient_bare_jid, conversation_jid, sender_jid, \
             stanza_id_by, stanza_id, class, reason, created_at_ms, last_message_body) \
             VALUES ('a@b.example', 'c@b.example', 'c@b.example/x', 'a@b.example', 's1', 'dm', \
             'offline_dm', 1, 'secret')",
        ],
    )
    .await;
    // The pending row survived the rebuild and the widened CHECK accepts the
    // new reason; an unknown one is still refused.
    assert_eq!(
        migrated
            .execute(
                "UPDATE notification_candidates SET suppressed_reason = 'message_retracted', \
                 last_message_body = NULL WHERE stanza_id = 's1' AND last_message_body = 'secret'",
                tenant_params![],
            )
            .await
            .expect("retracted reason is accepted"),
        1
    );
    assert!(migrated
        .execute(
            "UPDATE notification_candidates SET suppressed_reason = 'not_a_reason'",
            tenant_params![],
        )
        .await
        .is_err());
    migrated
        .query(
            "SELECT m.seq, c.retracted_at_ms FROM push_banner_marks m, notification_candidates c",
            tenant_params![],
        )
        .await
        .expect("banner marks and retraction marker");
    migrated.close().await.expect("close");
}

#[tokio::test]
async fn removing_a_caller_survives_restart_and_expires_with_the_binding() {
    let dir = TempDir::new().expect("tmp");
    let path = dir.path().join("v15.db");
    build_template(&path, TENANT_BASELINE_V11_SQL, 11)
        .await
        .expect("v11 template");
    let old = TenantDb::open(
        &path,
        TenantDbOptions::default().with_expected_schema_version(15),
    )
    .await
    .expect("open v15");
    for sql in [INSERT_NOTICE_PROVIDER, INSERT_NOTICE_BINDING] {
        old.execute(sql, tenant_params![]).await.expect("seed v15");
    }
    old.close().await.expect("close");
    let opts = || TenantDbOptions::default().with_expected_schema_version(TENANT_SCHEMA_VERSION);
    let db = TenantDb::open(&path, opts()).await.expect("migrate");
    let remove = "INSERT INTO call_admission (binding_id, account, decision) VALUES ('binding', 'alice@example', 'removed')";
    db.execute(remove, tenant_params![]).await.expect("remove");
    db.close().await.expect("close");
    let db = TenantDb::open(&path, opts()).await.expect("reopen");
    assert_eq!(count(&db, "call_admission").await, 1);
    db.execute("UPDATE call_sfu_bindings SET ended_at_ms=31, end_reason='completed' WHERE binding_id='binding'", tenant_params![]).await.expect("end");
    assert_eq!(count(&db, "call_admission").await, 0);
    assert!(db.execute(remove, tenant_params![]).await.is_err());
    db.close().await.expect("close");
}

#[tokio::test]
async fn conflicting_admission_schema_rolls_back_the_whole_migration() {
    let dir = TempDir::new().expect("tmp");
    let path = dir.path().join("v15-conflict.db");
    build_template(&path, TENANT_BASELINE_V11_SQL, 11)
        .await
        .expect("v11 template");
    let opts = || TenantDbOptions::default().with_expected_schema_version(15);
    let old = TenantDb::open(&path, opts()).await.expect("open v15");
    old.execute(
        "CREATE TABLE call_admission (conflict TEXT)",
        tenant_params![],
    )
    .await
    .expect("conflict");
    let before = schema_shape(&old).await;
    old.close().await.expect("close");
    assert!(TenantDb::open(
        &path,
        TenantDbOptions::default().with_expected_schema_version(TENANT_SCHEMA_VERSION)
    )
    .await
    .is_err());
    let reopened = TenantDb::open(&path, opts()).await.expect("still v15");
    assert_eq!(schema_shape(&reopened).await, before);
    reopened.close().await.expect("close");
}

/// #1585: rows written before v17 read as publishers, the only access the
/// trail could express, and the column takes nothing but the two values.
#[tokio::test]
async fn call_participants_recorded_before_media_access_read_as_publishers() {
    let dir = TempDir::new().expect("tmp");
    let path = dir.path().join("v16.db");
    build_template(&path, TENANT_BASELINE_V11_SQL, 11)
        .await
        .expect("v11 template");
    let old = TenantDb::open(
        &path,
        TenantDbOptions::default().with_expected_schema_version(16),
    )
    .await
    .expect("open v16");
    for sql in [
        INSERT_NOTICE_PROVIDER,
        INSERT_NOTICE_BINDING,
        "INSERT INTO call_audit_admissions (binding_id, identity, generation, subject_json, admission_revision) VALUES ('binding', 'alice@example/web', '', '{}', 11)",
        "INSERT INTO call_audit_participants (binding_id, identity, generation, room_sid, participant_sid, accepted_at_ms, departed) VALUES ('binding', 'alice@example/web', '', 'room', 'participant', 11, 0)",
    ] {
        old.execute(sql, tenant_params![]).await.expect("seed v16");
    }
    old.close().await.expect("close");

    let db = TenantDb::open(
        &path,
        TenantDbOptions::default().with_expected_schema_version(TENANT_SCHEMA_VERSION),
    )
    .await
    .expect("migrate");
    for table in ["call_audit_admissions", "call_audit_participants"] {
        let rows = db
            .query(
                format!("SELECT media_access FROM {table}"),
                tenant_params![],
            )
            .await
            .expect("read");
        assert_eq!(rows.len(), 1, "{table}");
        assert_eq!(rows[0].text(0).expect("text"), "publisher", "{table}");
        db.execute(
            format!("UPDATE {table} SET media_access='viewer'"),
            tenant_params![],
        )
        .await
        .expect("viewer");
        assert!(
            db.execute(
                format!("UPDATE {table} SET media_access='visitor'"),
                tenant_params![]
            )
            .await
            .is_err(),
            "{table} takes only publisher or viewer"
        );
    }
    db.close().await.expect("close");
}

/// A database at v17: the v11 fixture brought forward by the migrations
/// that precede scheduled meetings.
async fn version_seventeen(path: &std::path::Path) -> TenantDb {
    build_template(path, TENANT_BASELINE_V11_SQL, 11)
        .await
        .expect("v11 template");
    TenantDb::open(
        path,
        TenantDbOptions::default().with_expected_schema_version(17),
    )
    .await
    .expect("open v17")
}

/// #1571: v18 adds the meeting columns to the channel catalog and the
/// audit kind `meeting`, keeping every channel and audit record.
#[tokio::test]
async fn a_version_seventeen_database_gains_meeting_rooms_and_keeps_its_channels_and_audit_trail() {
    let dir = TempDir::new().expect("tmp");
    let path = dir.path().join("v17.db");
    let old = version_seventeen(&path).await;
    for sql in [
        "INSERT INTO channels (tenant_id, id, name, channel_type) VALUES ('a.example', 'general', 'General', 'text')",
        "INSERT INTO audit_records (record_id, occurred_at_ms, kind, event_type, room_jid, call_id, payload_json, correlation_id) \
         VALUES ('call-1', 10, 'call', 'call_started', 'room@muc.a.example', 'room@muc.a.example', '{\"event\":\"started\"}', 'correlation')",
        "INSERT INTO audit_records (record_id, occurred_at_ms, kind, event_type, space_jid, payload_json, correlation_id, trace_id) \
         VALUES ('mod-1', 11, 'moderation', 'test', 'space@spaces.a.example', '{}', 'other', 'trace')",
    ] {
        old.execute(sql, tenant_params![]).await.expect("seed v17");
    }
    assert!(
        old.execute(
            "INSERT INTO audit_records (record_id, occurred_at_ms, kind, event_type, payload_json, correlation_id) \
             VALUES ('meeting-0', 12, 'meeting', 'meeting_scheduled', '{}', 'c')",
            tenant_params![],
        )
        .await
        .is_err(),
        "v17 has no meeting kind"
    );
    old.close().await.expect("close");

    let db = TenantDb::open(
        &path,
        TenantDbOptions::default().with_expected_schema_version(TENANT_SCHEMA_VERSION),
    )
    .await
    .expect("migrate");
    let (fresh, _b) = two_tenants(&dir).await;
    assert_eq!(schema_shape(&db).await, schema_shape(&fresh).await);
    assert_eq!(table_names(&db).await, table_names(&fresh).await);

    let channels = db
        .query(
            "SELECT id, channel_type, meeting_event_id, meeting_organizer_jid, meeting_archive_due_ms, \
             meeting_cancelled_at_ms, archived_at_ms FROM channels",
            tenant_params![],
        )
        .await
        .expect("channels");
    assert_eq!(channels.len(), 1);
    assert_eq!(channels[0].text(0).expect("id"), "general");
    assert_eq!(channels[0].text(1).expect("type"), "text");
    for column in 2..7 {
        assert!(
            channels[0].text(column).is_err() && channels[0].i64(column).is_err(),
            "meeting column {column} of an existing channel is NULL"
        );
    }
    let records = db
        .query(
            "SELECT record_id, occurred_at_ms, kind, event_type, room_jid, space_jid, call_id, payload_json, correlation_id, trace_id \
             FROM audit_records ORDER BY record_id",
            tenant_params![],
        )
        .await
        .expect("audit");
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].text(0).expect("id"), "call-1");
    assert_eq!(records[0].i64(1).expect("time"), 10);
    assert_eq!(records[0].text(4).expect("room"), "room@muc.a.example");
    assert_eq!(records[0].text(6).expect("call"), "room@muc.a.example");
    assert_eq!(
        records[0].text(7).expect("payload"),
        "{\"event\":\"started\"}"
    );
    assert_eq!(records[1].text(0).expect("id"), "mod-1");
    assert_eq!(records[1].text(2).expect("kind"), "moderation");
    assert_eq!(records[1].text(5).expect("space"), "space@spaces.a.example");
    assert_eq!(records[1].text(9).expect("trace"), "trace");

    // The rebuilt table is still append-only.
    assert!(db
        .execute(
            "UPDATE audit_records SET occurred_at_ms = 20 WHERE record_id = 'call-1'",
            tenant_params![],
        )
        .await
        .is_err());
    assert!(db
        .execute(
            "INSERT INTO audit_records (record_id, occurred_at_ms, kind, event_type, room_jid, call_id, payload_json, correlation_id) \
             VALUES ('call-1', 30, 'call', 'call_started', 'room@muc.a.example', 'room@muc.a.example', '{}', 'correlation')",
            tenant_params![],
        )
        .await
        .is_err());
    db.close().await.expect("close");
}

/// #1571: a meeting record belongs to neither a call nor a moderated Space.
#[tokio::test]
async fn meeting_audit_records_name_no_call_and_no_space() {
    let dir = TempDir::new().expect("tmp");
    let (db, _b) = two_tenants(&dir).await;
    let insert = "INSERT INTO audit_records (record_id, occurred_at_ms, kind, event_type, room_jid, space_jid, call_id, binding_id, payload_json, correlation_id) \
                  VALUES (?1, 10, 'meeting', 'meeting_room_created', ?2, ?3, ?4, ?5, '{}', 'correlation')";
    let room = "event-1@muc.a.example";
    db.execute(
        insert,
        tenant_params!["m1", Some(room), None::<&str>, None::<&str>, None::<&str>],
    )
    .await
    .expect("a room record");
    db.execute(
        insert,
        tenant_params!["m2", None::<&str>, None::<&str>, None::<&str>, None::<&str>],
    )
    .await
    .expect("an event record without a room");
    for (space, call, binding) in [
        (Some("space@spaces.a.example"), None, None),
        (None, Some(room), None),
        (None, Some(room), Some("binding")),
        (None, None, Some("binding")),
    ] {
        let result = db
            .execute(
                insert,
                tenant_params!["m3", Some(room), space, call, binding],
            )
            .await;
        assert!(
            result.is_err(),
            "invalid meeting scope accepted: {space:?}, {call:?}, {binding:?}"
        );
    }
    assert_eq!(count(&db, "audit_records").await, 2);
}

/// #1571: an event has at most one live dedicated room; a room whose event
/// was cancelled does not stand in the way of a new one under the same id.
#[tokio::test]
async fn an_event_has_one_live_meeting_room_per_tenant() {
    let dir = TempDir::new().expect("tmp");
    let (db, _b) = two_tenants(&dir).await;
    let insert = "INSERT INTO channels (tenant_id, id, name, channel_type, meeting_event_id, meeting_cancelled_at_ms) \
                  VALUES (?1, ?2, 'Meeting', 'meeting', ?3, ?4)";
    db.execute(
        insert,
        tenant_params!["a.example", "event-1", Some("evt"), None::<i64>],
    )
    .await
    .expect("first room");
    assert!(
        db.execute(
            insert,
            tenant_params!["a.example", "event-2", Some("evt"), None::<i64>],
        )
        .await
        .is_err(),
        "a second live room for the event"
    );
    db.execute(
        insert,
        tenant_params!["other.example", "event-2", Some("evt"), None::<i64>],
    )
    .await
    .expect("the same event id at another tenant");
    db.execute(
        insert,
        tenant_params!["a.example", "event-3", Some("other-evt"), None::<i64>],
    )
    .await
    .expect("another event");
    db.execute(
        "UPDATE channels SET meeting_cancelled_at_ms = 5 WHERE tenant_id = 'a.example' AND id = 'event-1'",
        tenant_params![],
    )
    .await
    .expect("cancel");
    db.execute(
        insert,
        tenant_params!["a.example", "event-4", Some("evt"), None::<i64>],
    )
    .await
    .expect("a new room once the old one is cancelled");
    // Channels that are not meeting rooms are unconstrained.
    for id in ["general", "random"] {
        db.execute(
            insert,
            tenant_params!["a.example", id, None::<&str>, None::<i64>],
        )
        .await
        .expect("ordinary channel");
    }
}

/// A database at v18: the v11 fixture brought forward by the migrations
/// that precede the waiting-room level.
async fn version_eighteen(path: &std::path::Path) -> TenantDb {
    build_template(path, TENANT_BASELINE_V11_SQL, 11)
        .await
        .expect("v11 template");
    TenantDb::open(
        path,
        TenantDbOptions::default().with_expected_schema_version(18),
    )
    .await
    .expect("open v18")
}

/// #3336: v19 gives every existing room the default waiting-room level and
/// leaves every existing call without a raise. The deployment's shared
/// database is migrated the same way: it holds the rooms of every tenant.
#[tokio::test]
async fn a_version_eighteen_database_gains_the_waiting_room_level() {
    let dir = TempDir::new().expect("tmp");
    let path = dir.path().join("v18.db");
    let old = version_eighteen(&path).await;
    for sql in [
        "INSERT INTO channels (tenant_id, id, name) VALUES ('a.example', 'general', 'General')",
        "INSERT INTO channels (tenant_id, id, name) VALUES ('b.example', 'general', 'General')",
        INSERT_NOTICE_PROVIDER,
        INSERT_NOTICE_BINDING,
    ] {
        old.execute(sql, tenant_params![]).await.expect("seed v18");
    }
    old.close().await.expect("close");

    let db = TenantDb::open(
        &path,
        TenantDbOptions::default().with_expected_schema_version(TENANT_SCHEMA_VERSION),
    )
    .await
    .expect("migrate");
    let (fresh, _b) = two_tenants(&dir).await;
    assert_eq!(schema_shape(&db).await, schema_shape(&fresh).await);

    let levels = db
        .query(
            "SELECT waiting_room_level FROM channels ORDER BY tenant_id",
            tenant_params![],
        )
        .await
        .expect("levels");
    assert_eq!(levels.len(), 2);
    for row in &levels {
        assert_eq!(row.text(0).expect("level"), "outsiders");
    }
    let calls = db
        .query(
            "SELECT COUNT(*) FROM call_sfu_bindings WHERE waiting_room_raise IS NULL",
            tenant_params![],
        )
        .await
        .expect("calls");
    assert_eq!(calls[0].i64(0).expect("count"), 1);

    // A new database refuses what a migrated one does.
    for sql in [
        "INSERT INTO channels (tenant_id, id, name) VALUES ('a.example', 'general', 'General')",
        INSERT_NOTICE_PROVIDER,
        INSERT_NOTICE_BINDING,
    ] {
        fresh
            .execute(sql, tenant_params![])
            .await
            .expect("seed v19");
    }
    for (db, kind) in [(&db, "migrated"), (&fresh, "new")] {
        for refused in [
            "UPDATE channels SET waiting_room_level = 'nobody'",
            "UPDATE channels SET waiting_room_level = NULL",
            "UPDATE call_sfu_bindings SET waiting_room_raise = 'off'",
            "UPDATE call_sfu_bindings SET waiting_room_raise = 'nobody'",
        ] {
            assert!(
                db.execute(refused, tenant_params![]).await.is_err(),
                "{kind}: {refused}"
            );
        }
        db.execute(
            "UPDATE call_sfu_bindings SET waiting_room_raise = 'everyone'",
            tenant_params![],
        )
        .await
        .expect("a live call's binding takes a raise");
    }
    db.close().await.expect("close");
}

/// #3349: v20 adds the bindings of visitors' standings. Every room keeps its
/// row, no standing is bound, and a room's bindings end with the room.
#[tokio::test]
async fn a_version_nineteen_database_gains_the_bindings_of_visitors_standings() {
    const BIND: &str = "INSERT INTO visitor_standings \
         (tenant_id, scope_kind, scope_id, account, standing, home_lineage) VALUES";
    const LINEAGE: &str = "'6f9d3c3e-6f0e-4b57-9d8a-3f5f0f6f7a01'";
    let dir = TempDir::new().expect("tmp");
    let path = dir.path().join("v19.db");
    build_template(&path, TENANT_BASELINE_V11_SQL, 11)
        .await
        .expect("v11 template");
    let old = TenantDb::open(
        &path,
        TenantDbOptions::default().with_expected_schema_version(19),
    )
    .await
    .expect("open v19");
    let rooms = "INSERT INTO channels (tenant_id, id, name) VALUES \
         ('a.example', 'general', 'G'), ('a.example', 'other', 'O'), ('b.example', 'general', 'G')";
    old.execute(rooms, tenant_params![]).await.expect("rooms");
    old.close().await.expect("close");

    let db = TenantDb::open(
        &path,
        TenantDbOptions::default().with_expected_schema_version(TENANT_SCHEMA_VERSION),
    )
    .await
    .expect("migrate");
    let (fresh, _b) = two_tenants(&dir).await;
    assert_eq!(schema_shape(&db).await, schema_shape(&fresh).await);
    fresh.execute(rooms, tenant_params![]).await.expect("rooms");

    for (db, kind) in [(&db, "migrated"), (&fresh, "new")] {
        let count = |sql: &'static str| async move {
            db.query(sql, tenant_params![]).await.expect("count")[0]
                .i64(0)
                .expect("number")
        };
        assert_eq!(count("SELECT count(*) FROM channels").await, 3, "{kind}");
        assert_eq!(count("SELECT count(*) FROM visitor_standings").await, 0);
        for refused in [
            format!(
                "{BIND} ('a.example', 'room', 'general', 'bob@b.example', 'member', {LINEAGE})"
            ),
            format!("{BIND} ('a.example', 'call', 'general', 'bob@b.example', 'owner', {LINEAGE})"),
            format!(
                "{BIND} ('a.example', 'room', 'general', 'bob@b.example/web', 'owner', {LINEAGE})"
            ),
            format!("{BIND} ('a.example', 'room', 'general', 'bob@b.example', 'owner', '')"),
        ] {
            assert!(
                db.execute(refused.clone(), tenant_params![]).await.is_err(),
                "{kind}: {refused}"
            );
        }
        for bound in [
            "'a.example', 'room', 'general'",
            "'a.example', 'room', 'other'",
            "'a.example', 'space', 'general'",
            "'b.example', 'room', 'general'",
        ] {
            db.execute(
                format!("{BIND} ({bound}, 'bob@b.example', 'owner', {LINEAGE})"),
                tenant_params![],
            )
            .await
            .expect("bind");
        }
        db.execute(
            "DELETE FROM channels WHERE tenant_id = 'a.example' AND id = 'general'",
            tenant_params![],
        )
        .await
        .expect("destroy a room");
        assert_eq!(
            count(
                "SELECT count(*) FROM visitor_standings WHERE tenant_id = 'a.example' \
                 AND scope_kind = 'room' AND scope_id = 'general'"
            )
            .await,
            0,
            "{kind}: the destroyed room's bindings are gone"
        );
        assert_eq!(
            count("SELECT count(*) FROM visitor_standings").await,
            3,
            "{kind}: another room's, a Space's and another tenant's stay"
        );
    }
    db.close().await.expect("close");
}

#[tokio::test]
async fn v21_keeps_exact_waiting_room_accounts_until_the_binding_ends() {
    let dir = TempDir::new().expect("temporary directory");
    let path = dir.path().join("v20.db");
    build_template(&path, TENANT_BASELINE_V11_SQL, 11)
        .await
        .expect("v11 template");
    let old = TenantDb::open(
        &path,
        TenantDbOptions::default().with_expected_schema_version(20),
    )
    .await
    .expect("open v20");
    for sql in [
        INSERT_NOTICE_PROVIDER,
        INSERT_NOTICE_BINDING,
        "INSERT INTO call_sfu_bindings (binding_id, call_id, provider_id, started_at_ms, last_admitted_at_ms) VALUES ('direct', 'carol@example::call', 'provider', 11, 11)",
        "INSERT INTO call_sfu_bindings (binding_id, call_id, provider_id, started_at_ms, last_admitted_at_ms, termination_requested_at_ms, termination_cause) VALUES ('ending', 'ending@muc.example', 'provider', 11, 11, 20, 'sfu_drained')",
        "INSERT INTO call_audit_admissions (binding_id, identity, generation, subject_json, admission_revision) VALUES
           ('binding', 'Before@example/web', 'one', '{}', 11), ('binding', 'Before@example/a/b', 'two', '{}', 11),
           ('direct', 'carol@example/web', 'one', '{}', 11), ('ending', 'carol@example/web', 'one', '{}', 11)",
    ] {
        old.execute(sql, tenant_params![]).await.expect("seed v20");
    }
    old.close().await.expect("close v20");

    let opts = || TenantDbOptions::default().with_expected_schema_version(21);
    let db = TenantDb::open(&path, opts()).await.expect("migrate to v21");
    // Whoever was let into a live room call before the upgrade stays in it.
    let carried: Vec<_> = db
        .query(
            "SELECT binding_id, account, state FROM call_waiting_room",
            tenant_params![],
        )
        .await
        .expect("read admitted accounts")
        .iter()
        .map(|row| [0, 1, 2].map(|column| row.text(column).expect("text column").to_owned()))
        .collect();
    assert_eq!(carried, [["binding", "Before@example", "admitted"]]);
    let (fresh, _) = two_tenants(&dir).await;
    assert_eq!(schema_shape(&db).await, schema_shape(&fresh).await);

    const INSERT: &str =
        "INSERT INTO call_waiting_room (binding_id, account, state, changed_at_ms) VALUES (?, ?, ?, ?)";
    for account in ["alice@example", "Alice@example"] {
        db.execute(INSERT, tenant_params!["binding", account, "admitted", 30])
            .await
            .expect("admit exact account");
    }
    for (binding, account, state, time) in [
        ("binding", "alice@example", "admitted", 30),
        ("binding", "alice@example/web", "admitted", 30),
        ("binding", "", "admitted", 30),
        ("binding", "bob@example", "unknown", 30),
        ("binding", "bob@example", "admitted", -1),
        ("missing", "bob@example", "admitted", 30),
    ] {
        assert!(db
            .execute(INSERT, tenant_params![binding, account, state, time])
            .await
            .is_err());
    }

    db.close().await.expect("close");
    let db = TenantDb::open(&path, opts()).await.expect("reopen v21");
    assert_eq!(count(&db, "call_waiting_room").await, 3);
    db.execute(
        "UPDATE call_sfu_bindings SET ended_at_ms=31, end_reason='completed' WHERE binding_id='binding'",
        tenant_params![],
    )
    .await
    .expect("end call");
    assert_eq!(count(&db, "call_waiting_room").await, 0);
    assert!(db
        .execute(
            INSERT,
            tenant_params!["binding", "alice@example", "admitted", 32]
        )
        .await
        .is_err());
}

#[tokio::test]
async fn v21_validates_waiting_room_state_and_history() {
    let dir = TempDir::new().expect("temporary directory");
    let (db, _) = two_tenants(&dir).await;
    for sql in [INSERT_NOTICE_PROVIDER, INSERT_NOTICE_BINDING] {
        db.execute(sql, tenant_params![]).await.expect("seed call");
    }
    const INSERT: &str = "INSERT INTO call_waiting_room
        (binding_id, account, state, changed_at_ms, waiting_device, expires_at_ms,
         denial_count, last_wait_at_ms, previous_wait_at_ms, oldest_wait_at_ms)
        VALUES ('binding', 'bob@example', ?, 30, ?, ?, ?, ?, ?, ?)";
    for (state, device, expiry, denials, last, previous, oldest) in [
        ("waiting", None, Some(300030), 0, Some(30), None, None),
        (
            "waiting",
            Some("other@example/web"),
            Some(300030),
            0,
            Some(30),
            None,
            None,
        ),
        (
            "waiting",
            Some("bob@example"),
            Some(300030),
            0,
            Some(30),
            None,
            None,
        ),
        (
            "waiting",
            Some("bob@example/web"),
            None,
            0,
            Some(30),
            None,
            None,
        ),
        (
            "waiting",
            Some("bob@example/web"),
            Some(300030),
            0,
            None,
            None,
            None,
        ),
        (
            "waiting",
            Some("bob@example/web"),
            Some(300031),
            0,
            Some(30),
            None,
            None,
        ),
        (
            "admitted",
            Some("bob@example/web"),
            None,
            0,
            None,
            None,
            None,
        ),
        ("denied", None, None, 0, Some(30), None, None),
        ("withdrawn", None, None, 4, Some(30), Some(20), Some(10)),
        ("expired", None, None, 0, Some(30), None, Some(10)),
        ("expired", None, None, 0, Some(20), Some(30), None),
    ] {
        assert!(
            db.execute(
                INSERT,
                tenant_params![state, device, expiry, denials, last, previous, oldest]
            )
            .await
            .is_err(),
            "{state} {device:?} {expiry:?} {denials} {last:?} {previous:?} {oldest:?}"
        );
    }
    db.execute(
        INSERT,
        tenant_params!["waiting", "bob@example/web", 300030, 0, 30, 20, 10],
    )
    .await
    .expect("valid waiting row");
    for sql in [
        "UPDATE call_waiting_room SET denial_count=1.5",
        "UPDATE call_waiting_room SET changed_at_ms='invalid'",
        "UPDATE call_waiting_room SET last_wait_at_ms=29.5, expires_at_ms=300029.5",
        "UPDATE call_waiting_room SET account='other@example', waiting_device='other@example/web'",
    ] {
        assert!(db.execute(sql, tenant_params![]).await.is_err(), "{sql}");
    }
}

#[tokio::test]
async fn v21_validates_admission_notices_and_settles_owed_answers_at_the_end() {
    let dir = TempDir::new().expect("temporary directory");
    let (db, _) = two_tenants(&dir).await;
    for sql in [INSERT_NOTICE_PROVIDER, INSERT_NOTICE_BINDING] {
        db.execute(sql, tenant_params![]).await.expect("seed call");
    }
    db.execute(
        "INSERT INTO call_waiting_room
         (binding_id, account, state, changed_at_ms, waiting_device, expires_at_ms,
          last_wait_at_ms, denial_count, waiter_notice, waiter_device, moderator_notice)
         VALUES
          ('binding', 'ana@example', 'waiting', 30, 'ana@example/web', 300030,
           30, 0, 'waiting', 'ana@example/web', NULL),
          ('binding', 'bea@example', 'waiting', 30, 'bea@example/phone', 300030,
           30, 0, NULL, NULL, NULL),
          ('binding', 'cal@example', 'admitted', 35, NULL, NULL,
           30, 0, 'granted', 'cal@example/web', 'admitted'),
          ('binding', 'dei@example', 'denied', 36, NULL, NULL,
           30, 1, 'denied', 'dei@example/phone', 'denied'),
          ('binding', 'eli@example', 'expired', 37, NULL, NULL,
           30, 0, 'unanswered', 'eli@example/web', 'expired'),
          ('binding', 'fia@example', 'withdrawn', 38, NULL, NULL,
           30, 0, 'granted', 'fia@example/web', 'withdrawn'),
          ('binding', 'gia@example', 'withdrawn', 39, NULL, NULL,
           30, 0, NULL, NULL, 'withdrawn')",
        tenant_params![],
    )
    .await
    .expect("store owed admission notices");
    for sql in [
        "UPDATE call_waiting_room SET waiter_device=NULL WHERE account='ana@example'",
        "UPDATE call_waiting_room SET waiter_notice=NULL WHERE account='ana@example'",
        "UPDATE call_waiting_room SET waiter_device='ana@example' WHERE account='ana@example'",
        "UPDATE call_waiting_room SET waiter_device='ana@example/' WHERE account='ana@example'",
        "UPDATE call_waiting_room SET waiter_device='Ana@example/web' WHERE account='ana@example'",
        "UPDATE call_waiting_room SET waiter_device='bea@example/web' WHERE account='ana@example'",
        "UPDATE call_waiting_room SET waiter_device='ana@example/phone' WHERE account='ana@example'",
        "UPDATE call_waiting_room SET waiter_notice='unknown' WHERE account='ana@example'",
        "UPDATE call_waiting_room SET waiter_notice='granted' WHERE account='ana@example'",
        "UPDATE call_waiting_room SET moderator_notice='unknown' WHERE account='ana@example'",
        "UPDATE call_waiting_room SET moderator_notice='waiting' WHERE account='ana@example'",
        "UPDATE call_waiting_room SET moderator_notice='denied' WHERE account='ana@example'",
        "UPDATE call_waiting_room SET waiter_notice='waiting' WHERE account='cal@example'",
        "UPDATE call_waiting_room SET moderator_notice='waiting' WHERE account='cal@example'",
        "UPDATE call_waiting_room SET waiter_notice='unanswered' WHERE account='dei@example'",
        "UPDATE call_waiting_room SET moderator_notice='expired' WHERE account='dei@example'",
        "UPDATE call_waiting_room SET waiter_notice='denied' WHERE account='eli@example'",
        "UPDATE call_waiting_room SET moderator_notice='withdrawn' WHERE account='eli@example'",
        "UPDATE call_waiting_room SET waiter_notice='call-ended' WHERE account='fia@example'",
        "UPDATE call_waiting_room SET moderator_notice='admitted' WHERE account='fia@example'",
        "UPDATE call_waiting_room SET last_wait_at_ms=NULL WHERE account='cal@example'",
        "INSERT INTO call_waiting_room
         (binding_id, account, state, changed_at_ms, last_wait_at_ms, waiter_notice, waiter_device)
         VALUES ('binding', 'han@example', 'withdrawn', 40, 30, 'call-ended', 'han@example/web')",
    ] {
        assert!(db.execute(sql, tenant_params![]).await.is_err(), "{sql}");
    }

    db.execute(
        "UPDATE call_sfu_bindings SET ended_at_ms=40, end_reason='completed' WHERE binding_id='binding'",
        tenant_params![],
    )
    .await
    .expect("end the call");
    let rows = db
        .query(
            "SELECT account, state, changed_at_ms, waiter_notice, waiter_device
             FROM call_waiting_room WHERE waiting_device IS NULL AND expires_at_ms IS NULL
             AND moderator_notice IS NULL ORDER BY account",
            tenant_params![],
        )
        .await
        .expect("notices retained at end");
    let retained: Vec<_> = rows
        .iter()
        .map(|row| {
            (
                row.text(0).expect("account"),
                row.text(1).expect("state"),
                row.i64(2).expect("change time"),
                row.text(3).expect("waiter notice"),
                row.text(4).expect("waiter device"),
            )
        })
        .collect();
    assert_eq!(
        retained,
        [
            (
                "ana@example",
                "withdrawn",
                40,
                "call-ended",
                "ana@example/web"
            ),
            (
                "bea@example",
                "withdrawn",
                40,
                "call-ended",
                "bea@example/phone"
            ),
            (
                "cal@example",
                "withdrawn",
                40,
                "call-ended",
                "cal@example/web"
            ),
            ("dei@example", "denied", 36, "denied", "dei@example/phone"),
            (
                "eli@example",
                "expired",
                37,
                "unanswered",
                "eli@example/web"
            ),
            (
                "fia@example",
                "withdrawn",
                40,
                "call-ended",
                "fia@example/web"
            ),
        ],
    );
    assert_eq!(count(&db, "call_waiting_room").await, 6);
    assert!(db
        .execute(
            "UPDATE call_waiting_room SET moderator_notice='admitted' WHERE account='cal@example'",
            tenant_params![],
        )
        .await
        .is_err());
    db.close().await.expect("close");
}
