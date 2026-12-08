//! `waddle-server migrate-control-db` (ADR-0022, "Data migration").

use std::collections::BTreeSet;
use std::path::Path;

use waddle_server::migrate_control_db::catalog::{spec_of, Rule, Treatment, CATALOG};
use waddle_server::migrate_control_db::{
    domain_of, migrate, BaselineSchema, MigrateError, MigrateOptions, Report, TenantMapSpec,
};
use waddle_tenancy::tenant_db::{build_template, TenantDb, TenantDbOptions, Value};
use waddle_tenancy::tenant_schema::{TENANT_BASELINE_SQL, TENANT_SCHEMA_VERSION};

fn rule_columns(rule: &Rule) -> Vec<&'static str> {
    match *rule {
        Rule::Jid(columns) => columns.to_vec(),
        Rule::Domain(column) | Rule::JsonJid(column) | Rule::TenantScope(column) => vec![column],
        Rule::Via { local, .. } => local.to_vec(),
    }
}

#[tokio::test]
async fn every_baseline_table_has_a_catalog_entry() {
    let baseline = BaselineSchema::load().await.expect("baseline");
    let catalogued: BTreeSet<&str> = CATALOG.iter().map(|spec| spec.name).collect();
    assert_eq!(
        catalogued.len(),
        CATALOG.len(),
        "a table is catalogued twice"
    );
    let missing: Vec<&str> = baseline
        .tables()
        .filter(|table| !catalogued.contains(table))
        .collect();
    assert!(
        missing.is_empty(),
        "tables of the tenant baseline schema missing from the migration catalog: {missing:?}"
    );
    let baseline_tables: BTreeSet<&str> = baseline.tables().collect();
    for spec in CATALOG.iter().filter(|spec| !spec.source_only) {
        assert!(
            baseline_tables.contains(spec.name),
            "{} is catalogued but not in the tenant baseline",
            spec.name
        );
    }
}

#[tokio::test]
async fn every_rule_names_real_columns_and_owners() {
    let baseline = BaselineSchema::load().await.expect("baseline");
    for spec in CATALOG {
        let Treatment::Copy(rules) = spec.treatment else {
            continue;
        };
        let columns = baseline.columns_of(spec.name).expect("table");
        for rule in rules {
            for column in rule_columns(rule) {
                assert!(
                    columns.iter().any(|c| c == column),
                    "{}: rule column {column} is not a column",
                    spec.name
                );
            }
            if let Rule::Via {
                owner, owner_key, ..
            } = *rule
            {
                let owner_spec = spec_of(owner).expect("owner is catalogued");
                assert!(
                    matches!(owner_spec.treatment, Treatment::Copy(_)),
                    "{}: owner {owner} is not copied",
                    spec.name
                );
                let owner_columns = baseline.columns_of(owner).expect("owner table");
                for column in owner_key {
                    assert!(owner_columns.iter().any(|c| c == column));
                }
            }
        }
        for column in spec.null_columns {
            assert!(columns.iter().any(|c| c == column));
        }
    }
    baseline.insertion_order().expect("tables can be ordered");
}

/// A child of `ingress_effect_intents` placed by anything but its message can
/// land in another tenant's file than its parent (a room archive of one
/// tenant, a sender of another) and fail the foreign key on insert.
#[tokio::test]
async fn effect_intent_children_follow_their_message() {
    let database = turso::Builder::new_local(":memory:")
        .build()
        .await
        .expect("in-memory db");
    let conn = database.connect().expect("connect");
    conn.execute_batch(TENANT_BASELINE_SQL)
        .await
        .expect("baseline");
    let mut tables = Vec::new();
    let mut rows = conn
        .query(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' AND substr(name, 1, 8) <> '__turso_'",
            (),
        )
        .await
        .expect("tables");
    while let Some(row) = rows.next().await.expect("table row") {
        if let turso::Value::Text(name) = row.get_value(0).expect("name") {
            tables.push(name);
        }
    }
    drop(rows);
    let mut children: Vec<String> = Vec::new();
    for table in tables {
        let mut rows = conn
            .query(&format!("PRAGMA foreign_key_list(\"{table}\")"), ())
            .await
            .expect("foreign keys");
        while let Some(row) = rows.next().await.expect("foreign key row") {
            if row.get_value(2).ok() == Some(turso::Value::Text("ingress_effect_intents".into()))
                && !children.contains(&table)
            {
                children.push(table.clone());
            }
        }
    }
    assert!(children.iter().any(|t| t == "ingress_archive_dispatch"));
    let Treatment::Copy(parent_rules) = spec_of("ingress_effect_intents")
        .expect("intents")
        .treatment
    else {
        panic!("ingress_effect_intents is copied");
    };
    for child in &children {
        let Treatment::Copy(rules) = spec_of(child).expect("catalogued").treatment else {
            continue;
        };
        assert_eq!(rules, parent_rules, "{child} is not placed by its message");
    }
}

#[test]
fn domains_come_from_bare_full_and_domain_only_forms() {
    assert_eq!(domain_of("a@B.example/res").as_deref(), Some("b.example"));
    assert_eq!(domain_of("a@b.example").as_deref(), Some("b.example"));
    assert_eq!(domain_of("muc.b.example").as_deref(), Some("muc.b.example"));
    assert_eq!(domain_of(""), None);
}

/// An open plain-SQLite file; the file is released when this is dropped.
struct Opened {
    _database: turso::Database,
    connection: turso::Connection,
}

async fn open_file(path: &Path) -> Opened {
    let database = turso::Builder::new_local(path.to_str().expect("utf-8 path"))
        .build()
        .await
        .expect("open fixture database");
    let connection = database.connect().expect("fixture connection");
    Opened {
        _database: database,
        connection,
    }
}

async fn exec(opened: &Opened, sql: &str) {
    opened
        .connection
        .execute_batch(sql)
        .await
        .unwrap_or_else(|error| panic!("{error}: {sql}"));
}

/// A control database holding two tenants' rows (`a.example`, the default,
/// and `b.example`), in the shape of the baseline plus the control-only
/// tables.
async fn control_db(path: &Path) {
    let conn = open_file(path).await;
    exec(&conn, TENANT_BASELINE_SQL).await;
    exec(
        &conn,
        "CREATE TABLE tenant_placement_leases (tenant_id TEXT, expires_at_ms INTEGER);
         CREATE TABLE _migrations (version INTEGER);
         INSERT INTO _migrations VALUES (1);",
    )
    .await;
    exec(
        &conn,
        "INSERT INTO users (jid, username, xmpp_localpart, created_at, updated_at) VALUES
           ('alice@a.example', 'alice', 'alice', 'now', 'now'),
           ('bob@b.example', 'bob', 'bob', 'now', 'now'),
           ('carol@b.example', 'carol', 'carol', 'now', 'now');
         INSERT INTO roster_items (user_jid, contact_jid) VALUES
           ('alice@a.example', 'zed@a.example'),
           ('bob@b.example', 'carol@b.example');
         INSERT INTO sm_sessions (stream_id, user_id, full_jid, inbound_count, outbound_count,
             last_acked, detached_at_ms, max_resume_duration_ms, carbons_enabled,
             roster_interested, presence_available, presence_priority, bare_jid)
           VALUES ('s-a', 'alice', 'alice@a.example/x', 0, 0, 0, 0, 0, 0, 0, 0, 0, 'alice@a.example'),
                  ('s-b', 'bob', 'bob@b.example/x', 0, 0, 0, 0, 0, 0, 0, 0, 0, NULL);
         INSERT INTO sm_unacked (stream_id, sequence, stanza_xml, original_receipt_at_ms)
           VALUES ('s-a', 1, '<message/>', 0), ('s-b', 1, '<message/>', 0), ('s-b', 2, '<message/>', 0);
         INSERT INTO call_teardown_outbox (intent_id, call_id, identity, action, status,
             created_at_ms, updated_at_ms) VALUES
           ('i1', 'call-b', 'bob@b.example/x', 'remove_participant', 'queued', 0, 0);
         INSERT INTO call_teardown_outbox (intent_id, call_id, action, status,
             created_at_ms, updated_at_ms) VALUES
           ('i2', 'call-b', 'delete_room', 'queued', 0, 0);
         INSERT INTO clustering_muc_room_lifecycles (lifecycle_id, room_jid, revision, state,
             mutation_fingerprint, created_at, updated_at)
           VALUES ('l-b', 'room@muc.b.example', 1, 'tombstoned', 'f', 0, 0);
         INSERT INTO clustering_muc_destroy_outbox (attempt_id, payload_json, available_at_ms)
           VALUES ('att1', '{\"destroy\":{\"room\":\"room@muc.a.example\"}}', 0);
         INSERT INTO clustering_muc_destroy_outbox (attempt_id, payload_json, lifecycle_id,
             available_at_ms) VALUES ('att2', '{}', 'l-b', 0);
         INSERT INTO pending_delivery (row_id, recipient_jid, original_receipt_at, payload_kind)
           VALUES ('p1', 'bob@b.example', 1, 'transient'), ('p2', 'bob@b.example', 2, 'transient'),
                  ('p3', 'alice@a.example', 3, 'transient');
         INSERT INTO push_nodes (node, owner_bare_jid, app_id, status, created_at_ms, updated_at_ms)
           VALUES ('n-a', 'alice@a.example', 'app', 'active', 0, 0),
                  ('n-b', 'bob@b.example', 'app', 'active', 0, 0);
         INSERT INTO push_devices (device_id, node, platform, environment, status, created_at_ms,
             updated_at_ms) VALUES ('d1', 'n-b', 'apns', 'prod', 'active', 0, 0);
         INSERT INTO pubsub_nodes (owner_jid, node_name, access_model, publish_model, max_items,
             persist_items, deliver_payloads, notify_retract, notify_delete,
             send_last_published_item, created_at_ms)
           VALUES ('alice@a.example', 'n', 'open', 'publishers', 1, 1, 1, 0, 0, 'never', 0),
                  ('bob@b.example', 'n', 'open', 'publishers', 1, 1, 1, 0, 0, 'never', 0);
         INSERT INTO push_service_vapid_keys (kid, sealed_private_key, public_key,
             root_key_version, created_at_ms) VALUES ('k', 'sealed', x'01', 1, 0);
         INSERT INTO dnd_projection_source_version (id, current_version) VALUES (1, 7);
         INSERT INTO pending_auth (state, payload, expires_at_ms) VALUES ('st', 'p', 0);
         INSERT INTO channels (tenant_id, id, name) VALUES
           ('default', 'general', 'General'), ('b.example', 'general', 'General');
         INSERT INTO messages (id, tenant_id, channel_id, author_jid) VALUES
           ('m1', 'default', 'general', 'alice@a.example'),
           ('m2', 'b.example', 'general', 'bob@b.example');",
    )
    .await;
    // An ingress message whose owner rejected it: the destination admits a
    // decision only as 0 first, so the fixture walks the same steps.
    exec(
        &conn,
        "INSERT INTO ingress_messages (message_key, digest_version, digest, source_binding_version,
             source_bare_jid, source_auth_context_id, source_auth_context_version,
             source_auth_epoch)
           VALUES ('mk-src', 1, zeroblob(32), 1, 'bob@b.example', 'ctx', 1, 1);
         INSERT INTO ingress_messages (message_key, digest_version, digest)
           VALUES ('mk-child', 1, zeroblob(32));
         INSERT INTO ingress_origin_aliases (alias_key_hash, sender_bare_jid, target_kind,
             target_jid, origin_id, message_key, created_at)
           VALUES (zeroblob(32), 'bob@b.example', 1, 'x@b.example', 'o', 'mk-child', 'now');
         UPDATE ingress_messages SET owner_decision = 0 WHERE message_key = 'mk-src';
         INSERT INTO ingress_owner_rejections (source_message_key, child_message_key)
           VALUES ('mk-src', 'mk-child');
         UPDATE ingress_messages SET owner_decision = 2 WHERE message_key = 'mk-src';",
    )
    .await;
}

const DEPLOYMENT: &str = "6f1c2a52-0f43-4b52-9d8a-5d1f0a1b7c11";

fn options(dir: &Path) -> MigrateOptions {
    MigrateOptions {
        control_db: dir.join("control.db"),
        data_dir: dir.join("tenants"),
        tenants: TenantMapSpec {
            tenants: vec!["a.example".to_owned(), "b.example".to_owned()],
            default_tenant: "a.example".to_owned(),
            ..TenantMapSpec::default()
        },
        unattributed_tenant: None,
        force_empty_check: false,
        assume_server_stopped: false,
        dry_run: false,
        deployment_uuid: DEPLOYMENT.parse().expect("deployment uuid"),
    }
}

async fn fixture() -> (tempfile::TempDir, MigrateOptions) {
    let dir = tempfile::tempdir().expect("tempdir");
    control_db(&dir.path().join("control.db")).await;
    let options = options(dir.path());
    (dir, options)
}

async fn open_tenant(options: &MigrateOptions, tenant: &str) -> TenantDb {
    TenantDb::open(
        options.data_dir.join(format!("{tenant}.db")),
        TenantDbOptions::default().with_expected_schema_version(TENANT_SCHEMA_VERSION),
    )
    .await
    .expect("open tenant")
}

async fn count(db: &TenantDb, table: &str) -> i64 {
    db.query(format!("SELECT COUNT(*) FROM {table}"), Vec::<Value>::new())
        .await
        .expect("count")[0]
        .i64(0)
        .expect("int")
}

fn written(report: &Report, table: &str, tenant: &str) -> u64 {
    report
        .table(table)
        .unwrap_or_else(|| panic!("{table} reported"))
        .per_tenant
        .get(tenant)
        .copied()
        .unwrap_or(0)
}

#[tokio::test]
async fn migrates_two_tenants_into_their_own_files_with_matching_counts() {
    let (_dir, options) = fixture().await;
    let report = migrate(&options).await.expect("migrate");

    assert_eq!(written(&report, "users", "a.example"), 1);
    assert_eq!(written(&report, "users", "b.example"), 2);
    // A row without a JID follows its owner.
    assert_eq!(written(&report, "sm_unacked", "b.example"), 2);
    assert_eq!(written(&report, "call_teardown_outbox", "b.example"), 2);
    assert_eq!(written(&report, "call_teardown_outbox", "a.example"), 0);
    assert_eq!(written(&report, "push_devices", "b.example"), 1);
    // The destroy payload names a room; the lifecycle names the other.
    assert_eq!(
        written(&report, "clustering_muc_destroy_outbox", "a.example"),
        1
    );
    assert_eq!(
        written(&report, "clustering_muc_destroy_outbox", "b.example"),
        1
    );
    // The last-resort scope column reads as a domain.
    assert_eq!(written(&report, "channels", "a.example"), 1);
    assert_eq!(written(&report, "messages", "b.example"), 1);
    // Deployment-wide rows reach every tenant.
    assert_eq!(written(&report, "push_service_vapid_keys", "a.example"), 1);
    assert_eq!(written(&report, "push_service_vapid_keys", "b.example"), 1);
    // Transient auth rows are dropped and counted.
    let pending_auth = report.table("pending_auth").expect("pending_auth");
    assert_eq!(
        (pending_auth.outcome, pending_auth.source_rows),
        ("dropped", 1)
    );
    // Every reported table's rows went somewhere.
    for table in report.tables.iter().filter(|t| t.outcome == "copied") {
        assert_eq!(
            table.per_tenant.values().sum::<u64>(),
            table.source_rows,
            "{}",
            table.table
        );
    }

    let a = open_tenant(&options, "a.example").await;
    let b = open_tenant(&options, "b.example").await;
    assert_eq!(count(&a, "users").await, 1);
    assert_eq!(count(&b, "users").await, 2);
    assert_eq!(count(&b, "sm_unacked").await, 2);
    assert_eq!(count(&a, "push_nodes").await, 1);
    assert_eq!(count(&a, "pending_auth").await, 0);
    assert_eq!(count(&b, "push_service_vapid_keys").await, 1);
    let version = b
        .query(
            "SELECT current_version FROM dnd_projection_source_version",
            Vec::<Value>::new(),
        )
        .await
        .expect("version");
    assert_eq!(version[0].i64(0).expect("int"), 7);
    // The owner's decision survived the trigger-guarded insert.
    let decision = b
        .query(
            "SELECT owner_decision FROM ingress_messages WHERE message_key = 'mk-src'",
            Vec::<Value>::new(),
        )
        .await
        .expect("decision");
    assert_eq!(decision[0].i64(0).expect("int"), 2);
    assert_eq!(count(&b, "ingress_owner_rejections").await, 1);
    assert_eq!(count(&a, "ingress_messages").await, 0);
    // The destination allocates recovery ordinals per tenant, in the source's
    // order, from its own counter.
    let ordinals = b
        .query(
            "SELECT row_id, notification_recovery_ordinal FROM pending_delivery ORDER BY row_id",
            Vec::<Value>::new(),
        )
        .await
        .expect("ordinals");
    assert_eq!(ordinals.len(), 2);
    assert_eq!(ordinals[0].i64(1).expect("p1"), 1);
    assert_eq!(ordinals[1].i64(1).expect("p2"), 2);
}

#[tokio::test]
async fn refuses_a_destination_that_holds_data_unless_forced() {
    let (_dir, mut options) = fixture().await;
    migrate(&options).await.expect("first run");

    let refused = migrate(&options).await.expect_err("second run");
    assert!(matches!(refused, MigrateError::Refused(_)), "{refused}");
    // The refused run left the migrated data alone.
    let a = open_tenant(&options, "a.example").await;
    assert_eq!(count(&a, "users").await, 1);
    a.close().await.expect("close");

    options.force_empty_check = true;
    migrate(&options).await.expect("forced run");
    let aside = std::fs::read_dir(&options.data_dir)
        .expect("dir")
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().contains(".replaced-"))
        .count();
    assert_eq!(aside, 2, "each old file is moved aside, never deleted");
    let a = open_tenant(&options, "a.example").await;
    assert_eq!(count(&a, "users").await, 1);
}

// Open files are found through `/proc`, so only Linux can see a live holder.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn refuses_a_destination_file_a_server_has_open() {
    let (_dir, options) = fixture().await;
    migrate(&options).await.expect("first run");
    let live = open_tenant(&options, "a.example").await;
    let mut forced = options.clone();
    forced.force_empty_check = true;
    let refused = migrate(&forced).await.expect_err("live file");
    assert!(matches!(refused, MigrateError::Refused(_)), "{refused}");
    live.close().await.expect("close");
}

#[tokio::test]
async fn dry_run_writes_nothing() {
    let (_dir, mut options) = fixture().await;
    options.dry_run = true;
    let report = migrate(&options).await.expect("dry run");
    assert_eq!(written(&report, "users", "b.example"), 2);
    assert!(!options.data_dir.exists());
}

#[tokio::test]
async fn rows_no_rule_places_fail_the_run_unless_a_tenant_is_named() {
    let (dir, mut options) = fixture().await;
    let conn = open_file(&dir.path().join("control.db")).await;
    exec(
        &conn,
        "INSERT INTO users (jid, username, xmpp_localpart, created_at, updated_at) VALUES ('x@stranger.example', 'x', 'x', 'now', 'now')",
    )
    .await;
    drop(conn);

    let failed = migrate(&options).await.expect_err("unattributed");
    assert!(matches!(failed, MigrateError::Unattributed(_)), "{failed}");
    assert!(
        !options.data_dir.join("a.example.db").exists(),
        "a failed run removes the files it created"
    );

    options.unattributed_tenant = Some("a.example".to_owned());
    let report = migrate(&options).await.expect("with fallback");
    let users = report.table("users").expect("users");
    assert_eq!(users.placed_by_unattributed_tenant, 1);
    assert_eq!(written(&report, "users", "a.example"), 2);
}

#[tokio::test]
async fn refuses_tables_the_catalog_does_not_name() {
    let (dir, options) = fixture().await;
    let conn = open_file(&dir.path().join("control.db")).await;
    exec(&conn, "CREATE TABLE brand_new (x INTEGER)").await;
    drop(conn);
    let refused = migrate(&options).await.expect_err("unknown table");
    assert!(matches!(refused, MigrateError::Refused(_)), "{refused}");
}

#[tokio::test]
async fn refuses_audit_rows_in_the_legacy_source_even_with_a_fallback_tenant() {
    let (dir, mut options) = fixture().await;
    let conn = open_file(&dir.path().join("control.db")).await;
    exec(
        &conn,
        "INSERT INTO audit_records (record_id, occurred_at_ms, kind, event_type, payload_json, correlation_id) \
         VALUES ('r1', 10, 'call', 'policy_changed', '{}', 'correlation')",
    )
    .await;
    drop(conn);
    options.unattributed_tenant = Some("a.example".to_owned());
    let refused = migrate(&options).await.expect_err("unexpected audit rows");
    assert!(matches!(&refused, MigrateError::Refused(reason) if reason.contains("audit_records")));
    assert!(!options.data_dir.exists());
}

#[tokio::test]
async fn a_destination_holding_only_audit_rows_is_not_empty() {
    let (_dir, options) = fixture().await;
    std::fs::create_dir_all(&options.data_dir).expect("data directory");
    let path = options.data_dir.join("a.example.db");
    build_template(&path, TENANT_BASELINE_SQL, TENANT_SCHEMA_VERSION)
        .await
        .expect("destination template");
    let db = open_tenant(&options, "a.example").await;
    db.execute(
        "INSERT INTO audit_records (record_id, occurred_at_ms, kind, event_type, payload_json, correlation_id) \
         VALUES ('r1', 10, 'call', 'policy_changed', '{}', 'correlation')",
        Vec::<Value>::new(),
    )
    .await
    .expect("audit record");
    db.close().await.expect("close destination");
    let refused = migrate(&options).await.expect_err("nonempty destination");
    assert!(matches!(&refused, MigrateError::Refused(reason) if reason.contains("audit_records")));
    let db = open_tenant(&options, "a.example").await;
    assert_eq!(count(&db, "audit_records").await, 1);
    db.close().await.expect("close destination");
}

#[tokio::test]
async fn refuses_sfu_provider_rows_in_the_legacy_source_even_with_fallback() {
    let (dir, mut options) = fixture().await;
    let conn = open_file(&dir.path().join("control.db")).await;
    exec(&conn, "INSERT INTO call_sfu_providers (provider_id, kind, ws_url, api_key, state, created_at_ms) VALUES ('p1', 'shared', 'wss://sfu.example/', 'api-key', 'accepting', 10)").await;
    drop(conn);
    options.unattributed_tenant = Some("a.example".to_owned());
    let refused = migrate(&options)
        .await
        .expect_err("unexpected provider rows");
    assert!(
        matches!(&refused, MigrateError::Refused(reason) if reason.contains("call_sfu_providers"))
    );
    assert!(!options.data_dir.exists());
}

#[tokio::test]
async fn a_destination_holding_only_sfu_provider_rows_is_not_empty() {
    let (_dir, options) = fixture().await;
    std::fs::create_dir_all(&options.data_dir).expect("data directory");
    let path = options.data_dir.join("a.example.db");
    build_template(&path, TENANT_BASELINE_SQL, TENANT_SCHEMA_VERSION)
        .await
        .expect("destination template");
    let db = open_tenant(&options, "a.example").await;
    db.execute("INSERT INTO call_sfu_providers (provider_id, kind, ws_url, api_key, state, created_at_ms) VALUES ('p1', 'shared', 'wss://sfu.example/', 'api-key', 'accepting', 10)", Vec::<Value>::new())
        .await.expect("provider record");
    db.close().await.expect("close destination");
    let refused = migrate(&options).await.expect_err("nonempty destination");
    assert!(
        matches!(&refused, MigrateError::Refused(reason) if reason.contains("call_sfu_providers"))
    );
    let db = open_tenant(&options, "a.example").await;
    assert_eq!(count(&db, "call_sfu_providers").await, 1);
    db.close().await.expect("close destination");
}

#[tokio::test]
async fn refuses_a_control_db_a_server_still_leases() {
    let (dir, mut options) = fixture().await;
    let conn = open_file(&dir.path().join("control.db")).await;
    exec(
        &conn,
        "INSERT INTO tenant_placement_leases VALUES ('a.example', 99999999999999)",
    )
    .await;
    drop(conn);
    let refused = migrate(&options).await.expect_err("leased");
    assert!(matches!(refused, MigrateError::Refused(_)), "{refused}");
    options.assume_server_stopped = true;
    migrate(&options).await.expect("assumed stopped");
}

fn verify_only() -> waddle_server::config::LineageConfig {
    waddle_server::config::LineageConfig {
        deployment_uuid: Some(DEPLOYMENT.parse().expect("deployment uuid")),
        action: None,
    }
}

#[tokio::test]
async fn migrated_tenant_files_are_enrolled_and_pass_startup_verification() {
    use waddle_server::db::lineage::{bootstrap_tenant, verify_tenant};
    use waddle_server::db::Database;

    let (_dir, options) = fixture().await;
    let report = migrate(&options).await.expect("migrate");
    assert_eq!(report.lineage.len(), 2);

    // A second start: the startup bootstrap with no lineage action, then the
    // verify, succeeds on every file and attests the reported lineage.
    for tenant in ["a.example", "b.example"] {
        let db = open_tenant(&options, tenant).await;
        let database = Database::from_tenant_db(tenant, db.clone());
        bootstrap_tenant(&database, &verify_only())
            .await
            .expect("bootstrap without an action");
        let attested = verify_tenant(&database, &verify_only())
            .await
            .expect("verify");
        assert_eq!(
            Some(&attested.lineage_uuid.to_string()),
            report.lineage.get(tenant)
        );
        assert_eq!(attested.deployment_uuid.to_string(), DEPLOYMENT);
        drop(database);
        db.close().await.expect("close");
    }
    assert_ne!(
        report.lineage.get("a.example"),
        report.lineage.get("b.example")
    );
}

#[tokio::test]
async fn another_deployment_uuid_does_not_verify() {
    use waddle_server::db::lineage::verify_tenant;
    use waddle_server::db::Database;

    let (_dir, options) = fixture().await;
    migrate(&options).await.expect("migrate");
    let db = open_tenant(&options, "a.example").await;
    let database = Database::from_tenant_db("a.example", db.clone());
    let other = waddle_server::config::LineageConfig {
        deployment_uuid: Some(
            "00000000-0000-4000-8000-000000000001"
                .parse()
                .expect("uuid"),
        ),
        action: None,
    };
    verify_tenant(&database, &other)
        .await
        .expect_err("a different deployment");
    drop(database);
    db.close().await.expect("close");
}

#[tokio::test]
async fn dry_run_reports_no_lineage() {
    let (_dir, mut options) = fixture().await;
    options.dry_run = true;
    let report = migrate(&options).await.expect("dry run");
    assert!(report.lineage.is_empty());
}

/// A file of the retired per-tenant store, with one row when `rows` is set.
async fn legacy_store_file(path: &Path, rows: bool) {
    let db = TenantDb::open(path, TenantDbOptions::default())
        .await
        .expect("open legacy");
    for sql in [
        "CREATE TABLE users (id TEXT PRIMARY KEY)",
        "CREATE TABLE tenant_jobs (id TEXT PRIMARY KEY)",
        "CREATE TABLE tenant_placement_fence (id TEXT PRIMARY KEY)",
    ] {
        db.execute(sql.to_owned(), Vec::<Value>::new())
            .await
            .expect("legacy schema");
    }
    if rows {
        db.execute(
            "INSERT INTO users (id) VALUES ('x')".to_owned(),
            Vec::<Value>::new(),
        )
        .await
        .expect("legacy row");
    }
    db.close().await.expect("close legacy");
}

#[tokio::test]
async fn moves_aside_empty_files_of_the_retired_tenant_store() {
    let (_dir, options) = fixture().await;
    std::fs::create_dir_all(&options.data_dir).expect("data dir");
    for tenant in ["a.example", "b.example"] {
        legacy_store_file(&options.data_dir.join(format!("{tenant}.db")), false).await;
    }
    migrate(&options)
        .await
        .expect("migrate over empty legacy files");

    let aside = std::fs::read_dir(&options.data_dir)
        .expect("dir")
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().contains(".replaced-"))
        .count();
    assert_eq!(aside, 2, "the old files are moved aside, never deleted");
    let a = open_tenant(&options, "a.example").await;
    assert_eq!(count(&a, "users").await, 1);
}

#[tokio::test]
async fn refuses_a_retired_tenant_store_file_that_holds_rows() {
    let (_dir, options) = fixture().await;
    std::fs::create_dir_all(&options.data_dir).expect("data dir");
    legacy_store_file(&options.data_dir.join("a.example.db"), true).await;

    let refused = migrate(&options).await.expect_err("refused");
    assert!(matches!(refused, MigrateError::Refused(_)), "{refused}");
    assert!(options.data_dir.join("a.example.db").exists());
}
