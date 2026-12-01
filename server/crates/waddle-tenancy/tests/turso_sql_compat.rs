//! SQL shapes the Waddle stores use, run against a database provisioned from
//! the tenant baseline on turso 0.8.4 (ADR-0022).
//!
//! Each test mirrors a real statement shape from `waddle-server` /
//! `waddle-xmpp` against the real baseline tables. Working features are
//! asserted. Features turso 0.8.4 rejects are asserted to fail with the
//! expected error, so CI stays green while the gap stays documented; each such
//! test names its workaround. If turso fixes a gap, the test fails and should
//! be flipped to an ordinary assertion.

use tempfile::TempDir;
use waddle_tenancy::tenant_db::{
    build_template, provision_from_template, Row, TenantDb, TenantDbError, TenantDbOptions, TxMode,
    Value,
};
use waddle_tenancy::tenant_params;
use waddle_tenancy::tenant_schema::{TENANT_BASELINE_SQL, TENANT_SCHEMA_VERSION};

/// A tenant database provisioned from the baseline template.
async fn fresh() -> (TempDir, TenantDb) {
    let dir = TempDir::new().expect("tmp");
    let template = dir.path().join("template.db");
    build_template(&template, TENANT_BASELINE_SQL, TENANT_SCHEMA_VERSION)
        .await
        .expect("build template");
    let path = dir.path().join("tenant.db");
    provision_from_template(&template, &path)
        .await
        .expect("provision");
    let opts = TenantDbOptions::default().with_expected_schema_version(TENANT_SCHEMA_VERSION);
    let db = TenantDb::open(&path, opts).await.expect("open");
    (dir, db)
}

async fn run(db: &TenantDb, sql: &str, params: Vec<Value>) -> Vec<Row> {
    db.query(sql, params)
        .await
        .unwrap_or_else(|e| panic!("query failed: {e}\n{sql}"))
}

async fn exec(db: &TenantDb, sql: &str, params: Vec<Value>) -> u64 {
    db.execute(sql, params)
        .await
        .unwrap_or_else(|e| panic!("execute failed: {e}\n{sql}"))
}

fn texts(rows: &[Row], idx: usize) -> Vec<String> {
    rows.iter()
        .map(|r| r.text(idx).expect("text").to_owned())
        .collect()
}

fn err_text(e: &TenantDbError) -> String {
    format!("{e:?} / {e}")
}

async fn seed_mam(db: &TenantDb, rows: &[(&str, &str, &str, Option<&str>)]) {
    // (room_jid, archive_seq) is UNIQUE, so give every row a distinct seq.
    for (n, (id, room, ts, body)) in (100_i64..).zip(rows.iter()) {
        exec(
            db,
            "INSERT INTO mam_messages (id, room_jid, timestamp, from_jid, to_jid, body, archive_seq) \
             VALUES (?1, ?2, ?3, 'a@x', 'b@x', ?4, ?5)",
            tenant_params![*id, *room, *ts, *body, n],
        )
        .await;
    }
}

// ---------------------------------------------------------------- windows

#[tokio::test]
async fn window_row_number_partition_directory_shape() {
    // auth/directory.rs: CTE UNION ALL + ROW_NUMBER() OVER (PARTITION BY .. ORDER BY ..)
    let (_d, db) = fresh().await;
    exec(
        &db,
        "INSERT INTO users (jid, username, xmpp_localpart, created_at, updated_at, tenant_id) \
         VALUES ('al@x', 'alice', 'al', 't', 't', 'default')",
        tenant_params![],
    )
    .await;
    exec(
        &db,
        "INSERT INTO native_users (username, domain, password_hash, salt, stored_key, server_key) \
         VALUES ('al', 'x', 'h', 's', x'00', x'00')",
        tenant_params![],
    )
    .await;
    let rows = run(
        &db,
        "WITH accounts AS ( \
             SELECT username, xmpp_localpart, display_name, avatar_url, 0 AS source \
             FROM users WHERE tenant_id = ? \
             UNION ALL \
             SELECT username, username, NULL, NULL, 1 FROM native_users WHERE domain = ? \
         ), ranked AS ( \
             SELECT *, ROW_NUMBER() OVER (PARTITION BY xmpp_localpart ORDER BY source, username) AS position \
             FROM accounts \
         ) \
         SELECT username, xmpp_localpart FROM ranked \
         WHERE position = 1 AND (LOWER(username) LIKE ? ESCAPE '\\' OR LOWER(xmpp_localpart) LIKE ? ESCAPE '\\') \
         ORDER BY CASE WHEN LOWER(xmpp_localpart) = ? THEN 0 ELSE 2 END, username LIMIT ?",
        tenant_params!["default", "x", "%al%", "%al%", "al", 10_i64],
    )
    .await;
    assert_eq!(texts(&rows, 0), ["alice"]);
    assert_eq!(texts(&rows, 1), ["al"]);
}

#[tokio::test]
async fn window_max_over_partition_rows_between() {
    // pending_delivery: MAX(x) OVER (PARTITION BY .. ORDER BY .. NULLS FIRST ROWS BETWEEN ..)
    let (_d, db) = fresh().await;
    let rows = run(
        &db,
        "WITH t(k, o, id) AS (VALUES ('a', 1, 5), ('a', 2, 3), ('b', 1, 9), ('a', NULL, 7)) \
         SELECT id, MAX(id) OVER (PARTITION BY k ORDER BY o ASC NULLS FIRST, id ASC \
                ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS fifo \
         FROM t ORDER BY k, o ASC NULLS FIRST, id",
        tenant_params![],
    )
    .await;
    let got: Vec<(i64, i64)> = rows
        .iter()
        .map(|r| (r.i64(0).expect("id"), r.i64(1).expect("fifo")))
        .collect();
    assert_eq!(got, [(7, 7), (5, 7), (3, 7), (9, 9)]);
}

#[tokio::test]
async fn window_max_over_whole_partition() {
    let (_d, db) = fresh().await;
    let rows = run(
        &db,
        "WITH t(k, v) AS (VALUES ('a', 1), ('a', 4), ('b', 2)) \
         SELECT k, v, MAX(v) OVER (PARTITION BY k) FROM t ORDER BY k, v",
        tenant_params![],
    )
    .await;
    let got: Vec<i64> = rows.iter().map(|r| r.i64(2).expect("max")).collect();
    assert_eq!(got, [4, 4, 2]);
}

#[tokio::test]
async fn window_row_number_in_update_from_mam_backfill() {
    // mam sqlx_store/schema.rs backfill: UPDATE .. AS target SET .. FROM (window subquery) AS ranked
    let (_d, db) = fresh().await;
    seed_mam(
        &db,
        &[
            ("m1", "r1", "2024-01-02", Some("b")),
            ("m2", "r1", "2024-01-01", Some("a")),
            ("m3", "r2", "2024-01-05", Some("c")),
        ],
    )
    .await;
    exec(
        &db,
        "UPDATE mam_messages AS target SET archive_seq = ranked.rn FROM ( \
             SELECT id, ROW_NUMBER() OVER (PARTITION BY room_jid ORDER BY timestamp ASC, id ASC) AS rn \
             FROM mam_messages) AS ranked WHERE target.id = ranked.id",
        tenant_params![],
    )
    .await;
    let rows = run(
        &db,
        "SELECT id, archive_seq FROM mam_messages ORDER BY id",
        tenant_params![],
    )
    .await;
    let got: Vec<i64> = rows.iter().map(|r| r.i64(1).expect("seq")).collect();
    assert_eq!(got, [2, 1, 1]);
}

#[tokio::test]
async fn pending_delivery_ordered_claim_update_returning() {
    // pending_delivery/database/implementation.rs: the whole ordered-claim
    // statement (CTE chain, AS MATERIALIZED, window functions, UPDATE ..
    // RETURNING with correlated subqueries), in an interactive tx.
    let (_d, db) = fresh().await;
    seed_mam(
        &db,
        &[("a1", "room@x", "t", None), ("a2", "room@x", "t", None)],
    )
    .await;
    exec(
        &db,
        "UPDATE mam_messages SET archive_seq = CASE id WHEN 'a1' THEN 1 ELSE 2 END",
        tenant_params![],
    )
    .await;
    for (row, archive) in [("r1", "a2"), ("r2", "a1")] {
        exec(
            &db,
            "INSERT INTO pending_delivery (row_id, recipient_jid, original_receipt_at, payload_kind, \
             archive_stanza_by, archive_stanza_id) VALUES (?1, 'u@x', 1, 'archived', 'room@x', ?2)",
            tenant_params![row, archive],
        )
        .await;
    }
    let sql = "WITH eligible AS ( \
             SELECT row_id, payload_kind, (SELECT MAX(archive_seq) FROM mam_messages m \
                 WHERE m.room_jid = pending_delivery.archive_stanza_by \
                 AND (m.id = pending_delivery.archive_stanza_id OR m.stanza_id = pending_delivery.archive_stanza_id)) AS ordinal \
             FROM pending_delivery WHERE recipient_jid = ? AND flushed_in_session IS NULL \
         ), merged AS ( \
             SELECT row_id, ordinal, MAX(row_id) OVER (PARTITION BY payload_kind \
                 ORDER BY ordinal ASC NULLS FIRST, row_id ASC \
                 ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS fifo_key \
             FROM eligible \
         ), candidates AS MATERIALIZED ( \
             SELECT row_id, ordinal, ROW_NUMBER() OVER ( \
                 ORDER BY fifo_key ASC, ordinal ASC NULLS FIRST, row_id ASC) AS claim_order \
             FROM merged ORDER BY fifo_key ASC, ordinal ASC NULLS FIRST, row_id ASC LIMIT ? \
         ) \
         UPDATE pending_delivery SET flushed_in_session = ?, claimed_at_ms = ?, claim_token = ?, claim_offered = 0 \
         WHERE flushed_in_session IS NULL AND row_id IN (SELECT row_id FROM candidates) \
         RETURNING row_id, (SELECT ordinal FROM candidates WHERE candidates.row_id = pending_delivery.row_id), \
                   (SELECT claim_order FROM candidates WHERE candidates.row_id = pending_delivery.row_id)";
    let mut tx = db.begin(TxMode::Write).await.expect("begin");
    let rows = tx
        .query(sql, tenant_params!["u@x", 10_i64, "sess", 5_i64, "tok"])
        .await
        .expect("claim in tx");
    tx.commit().await.expect("commit");
    let mut got: Vec<(String, i64, i64)> = rows
        .iter()
        .map(|r| {
            (
                r.text(0).expect("row").to_owned(),
                r.i64(1).expect("ordinal"),
                r.i64(2).expect("order"),
            )
        })
        .collect();
    got.sort();
    assert_eq!(
        got,
        [("r1".to_owned(), 2, 2), ("r2".to_owned(), 1, 1)],
        "claim_order follows archive ordinal, not row id"
    );
}

// ------------------------------------------------------------------- json

async fn seed_intent(db: &TenantDb, payload: &str) {
    exec(
        db,
        "INSERT INTO ingress_messages (message_key, digest_version, digest) VALUES ('mk', 1, ?1)",
        tenant_params![vec![0_u8; 32]],
    )
    .await;
    exec(
        db,
        "INSERT INTO ingress_effect_intents (message_key, effect_ordinal, kind, semantic_identity_hash, \
         payload_version, payload) VALUES ('mk', '0', 21, ?1, 1, ?2)",
        tenant_params![vec![1_u8; 32], payload.as_bytes().to_vec()],
    )
    .await;
}

#[tokio::test]
async fn json_extract_over_blob_payload() {
    // inbox/implementation.rs: json_extract(CAST(i.payload AS TEXT), '$.intent.mutation')
    let (_d, db) = fresh().await;
    seed_intent(
        &db,
        r#"{"intent":{"mutation":{"room":"r@x","n":7,"archive_stanza_id":{"id":"s1"}}}}"#,
    )
    .await;
    let rows = run(
        &db,
        "SELECT json_extract(json_extract(CAST(i.payload AS TEXT), '$.intent.mutation'), '$.room'), \
                json_extract(json_extract(CAST(i.payload AS TEXT), '$.intent.mutation'), '$.n'), \
                json_extract(json_extract(CAST(i.payload AS TEXT), '$.intent.mutation'), '$.archive_stanza_id.id') \
         FROM ingress_effect_intents i WHERE i.kind = 21",
        tenant_params![],
    )
    .await;
    assert_eq!(rows[0].text(0).expect("room"), "r@x");
    assert_eq!(rows[0].i64(1).expect("n"), 7);
    assert_eq!(rows[0].text(2).expect("id"), "s1");
}

#[tokio::test]
async fn json_each_iterates_array_and_object() {
    let (_d, db) = fresh().await;
    let rows = run(
        &db,
        "SELECT value FROM json_each('[\"a\",\"b\",\"c\"]') ORDER BY key",
        tenant_params![],
    )
    .await;
    assert_eq!(texts(&rows, 0), ["a", "b", "c"]);
    let rows = run(
        &db,
        "SELECT j.key, j.value FROM json_each('{\"x\":1,\"y\":2}') AS j ORDER BY j.key",
        tenant_params![],
    )
    .await;
    assert_eq!(texts(&rows, 0), ["x", "y"]);
}

// ------------------------------------------------------------------- glob

#[tokio::test]
async fn glob_case_class_patterns_on_mam_body() {
    // waddle-xmpp mam sqlx_store/query.rs: body GLOB '*[hH][eE]..*', with
    // metacharacters as one-character classes and non-ASCII case classes.
    let (_d, db) = fresh().await;
    seed_mam(
        &db,
        &[
            ("m1", "r", "1", Some("Hello World")),
            ("m2", "r", "2", Some("a*b")),
            ("m3", "r", "3", Some("ÜBER cool")),
            ("m4", "r", "4", None),
        ],
    )
    .await;
    for (pattern, expect) in [
        ("*[hH][eE][lL][lL][oO]*", vec!["m1"]),
        ("*a[*]b*", vec!["m2"]),
        ("*[üÜ][bB][eE][rR]*", vec!["m3"]),
        ("*zzz*", vec![]),
    ] {
        let rows = run(
            &db,
            "SELECT id FROM mam_messages WHERE room_jid = ?1 AND body GLOB ?2 ORDER BY id",
            tenant_params!["r", pattern],
        )
        .await;
        assert_eq!(texts(&rows, 0), expect, "pattern {pattern}");
    }
}

// -------------------------------------------------------------- recursive

#[tokio::test]
async fn with_recursive_select_and_insert_select() {
    // push_service/observability.rs: WITH RECURSIVE seq .. INSERT .. SELECT .. FROM seq
    let (_d, db) = fresh().await;
    let rows = run(
        &db,
        "WITH RECURSIVE ids(n) AS (SELECT 0 UNION ALL SELECT n + 1 FROM ids WHERE n < ?) SELECT count(*), max(n) FROM ids",
        tenant_params![99_i64],
    )
    .await;
    assert_eq!(rows[0].i64(0).expect("count"), 100);
    assert_eq!(rows[0].i64(1).expect("max"), 99);
    exec(
        &db,
        "WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 500) \
         INSERT INTO inbox_entries (user_jid, partner_jid, kind, last_stanza_id, last_updated) \
         SELECT 'u@x', 'p' || CAST(n AS TEXT), 'dm', 's', n FROM seq",
        tenant_params![],
    )
    .await;
    let rows = run(&db, "SELECT count(*) FROM inbox_entries", tenant_params![]).await;
    assert_eq!(rows[0].i64(0).expect("count"), 500);
}

// ----------------------------------------------------------- update .. from

#[tokio::test]
async fn update_from_join_without_window() {
    let (_d, db) = fresh().await;
    seed_mam(
        &db,
        &[("m1", "r1", "1", Some("x")), ("m2", "r1", "2", Some("y"))],
    )
    .await;
    exec(
        &db,
        "CREATE TABLE seqs (id TEXT PRIMARY KEY, s INTEGER NOT NULL)",
        tenant_params![],
    )
    .await;
    exec(
        &db,
        "INSERT INTO seqs VALUES ('m1', 10), ('m2', 20)",
        tenant_params![],
    )
    .await;
    exec(
        &db,
        "UPDATE mam_messages SET archive_seq = seqs.s FROM seqs WHERE mam_messages.id = seqs.id",
        tenant_params![],
    )
    .await;
    let rows = run(
        &db,
        "SELECT archive_seq FROM mam_messages ORDER BY id",
        tenant_params![],
    )
    .await;
    assert_eq!(rows[0].i64(0).expect("s"), 10);
    assert_eq!(rows[1].i64(0).expect("s"), 20);
}

// ----------------------------------------------------------------- upserts

#[tokio::test]
async fn insert_or_ignore_or_replace_and_on_conflict() {
    let (_d, db) = fresh().await;
    let ins = "INSERT OR IGNORE INTO channels (id, name) VALUES (?1, ?2)";
    assert_eq!(exec(&db, ins, tenant_params!["c1", "one"]).await, 1);
    assert_eq!(exec(&db, ins, tenant_params!["c1", "dup"]).await, 0);
    exec(
        &db,
        "INSERT OR REPLACE INTO channels (id, name) VALUES ('c1', 'replaced')",
        tenant_params![],
    )
    .await;
    let rows = run(
        &db,
        "SELECT name FROM channels WHERE id = 'c1'",
        tenant_params![],
    )
    .await;
    assert_eq!(texts(&rows, 0), ["replaced"]);
    // topology.rs shape: ON CONFLICT (..) DO UPDATE SET col = excluded.col
    exec(
        &db,
        "INSERT INTO channels (tenant_id, id, name, description, is_default, channel_type, members_only, public_room) \
         VALUES ('default', 'c1', 'upserted', 'd', 1, 'text', 0, 0) \
         ON CONFLICT (tenant_id, id) DO UPDATE SET name = excluded.name, description = excluded.description, \
         is_default = excluded.is_default, members_only = excluded.members_only, public_room = excluded.public_room",
        tenant_params![],
    )
    .await;
    let rows = run(
        &db,
        "SELECT name, description, is_default, members_only FROM channels WHERE id = 'c1'",
        tenant_params![],
    )
    .await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].text(0).expect("name"), "upserted");
    assert_eq!(rows[0].text(1).expect("description"), "d");
    assert_eq!(rows[0].i64(2).expect("is_default"), 1);
    assert_eq!(rows[0].i64(3).expect("members_only"), 0);
    // DO NOTHING and conditional DO UPDATE .. WHERE
    exec(
        &db,
        "INSERT INTO channels (id, name) VALUES ('c1', 'x') ON CONFLICT DO NOTHING",
        tenant_params![],
    )
    .await;
    exec(
        &db,
        "INSERT INTO channels (id, name) VALUES ('c1', 'guarded') ON CONFLICT (tenant_id, id) \
         DO UPDATE SET name = excluded.name WHERE channels.position > 5",
        tenant_params![],
    )
    .await;
    let rows = run(
        &db,
        "SELECT name FROM channels WHERE id = 'c1'",
        tenant_params![],
    )
    .await;
    assert_eq!(rows[0].text(0).expect("name"), "upserted");
}

// ---------------------------------------------------------------- returning

#[tokio::test]
async fn returning_through_query_and_interactive_tx() {
    let (_d, db) = fresh().await;
    let rows = run(
        &db,
        "INSERT INTO channels (id, name) VALUES ('c1', 'one') RETURNING id, name, position",
        tenant_params![],
    )
    .await;
    assert_eq!(rows[0].text(1).expect("name"), "one");
    let rows = run(
        &db,
        "UPDATE channels SET position = position + 3 WHERE id = ?1 RETURNING position",
        tenant_params!["c1"],
    )
    .await;
    assert_eq!(rows[0].i64(0).expect("position"), 3);

    let mut tx = db.begin(TxMode::Write).await.expect("begin");
    let rows = tx
        .query(
            "INSERT INTO channels (id, name) VALUES ('c2', 'two') RETURNING id",
            tenant_params![],
        )
        .await
        .expect("insert returning in tx");
    assert_eq!(rows[0].text(0).expect("id"), "c2");
    let rows = tx
        .query(
            "UPDATE channels SET name = 'two!' WHERE id = 'c2' RETURNING name",
            tenant_params![],
        )
        .await
        .expect("update returning in tx");
    assert_eq!(rows[0].text(0).expect("name"), "two!");
    let rows = tx
        .query(
            "DELETE FROM channels WHERE id = 'c2' RETURNING id, name",
            tenant_params![],
        )
        .await
        .expect("delete returning in tx");
    assert_eq!(texts(&rows, 1), ["two!"]);
    tx.commit().await.expect("commit");
}

#[tokio::test]
async fn execute_rejects_row_returning_statements() {
    // API caveat: execute() cannot run RETURNING; stores must call query().
    let (_d, db) = fresh().await;
    let err = db
        .execute(
            "INSERT INTO channels (id, name) VALUES ('c1', 'one') RETURNING id",
            tenant_params![],
        )
        .await
        .expect_err("execute with RETURNING");
    eprintln!("execute(RETURNING) error: {}", err_text(&err));
}

#[tokio::test]
async fn delete_returning_multiple_rows() {
    let (_d, db) = fresh().await;
    for i in 0..5_i64 {
        exec(
            &db,
            "INSERT INTO inbox_entries (user_jid, partner_jid, kind, last_stanza_id, last_updated) \
             VALUES ('u', ?1, 'dm', 's', ?2)",
            tenant_params![format!("p{i}"), i],
        )
        .await;
    }
    let rows = run(
        &db,
        "DELETE FROM inbox_entries WHERE last_updated < ?1 RETURNING partner_jid, last_updated",
        tenant_params![3_i64],
    )
    .await;
    assert_eq!(rows.len(), 3);
    let left = run(&db, "SELECT count(*) FROM inbox_entries", tenant_params![]).await;
    assert_eq!(left[0].i64(0).expect("count"), 2);
}

// -------------------------------------------------------------- savepoints

#[tokio::test]
async fn savepoint_release_and_rollback_to_in_interactive_tx() {
    let (_d, db) = fresh().await;
    let mut tx = db.begin(TxMode::Write).await.expect("begin");
    tx.execute(
        "INSERT INTO channels (id, name) VALUES ('keep', 'k')",
        tenant_params![],
    )
    .await
    .expect("insert");
    tx.execute("SAVEPOINT sp1", tenant_params![])
        .await
        .expect("savepoint");
    tx.execute(
        "INSERT INTO channels (id, name) VALUES ('gone', 'g')",
        tenant_params![],
    )
    .await
    .expect("insert");
    tx.execute("ROLLBACK TO sp1", tenant_params![])
        .await
        .expect("rollback to");
    tx.execute("RELEASE sp1", tenant_params![])
        .await
        .expect("release");
    tx.execute("SAVEPOINT sp2", tenant_params![])
        .await
        .expect("savepoint");
    tx.execute(
        "INSERT INTO channels (id, name) VALUES ('kept2', 'k2')",
        tenant_params![],
    )
    .await
    .expect("insert");
    tx.execute("RELEASE SAVEPOINT sp2", tenant_params![])
        .await
        .expect("release");
    tx.commit().await.expect("commit");
    let rows = run(&db, "SELECT id FROM channels ORDER BY id", tenant_params![]).await;
    assert_eq!(texts(&rows, 0), ["keep", "kept2"]);
}

#[tokio::test]
async fn savepoint_in_closure_transaction_and_outside_tx() {
    let (_d, db) = fresh().await;
    db.transaction(|tx| {
        tx.execute_batch(
            "SAVEPOINT a; INSERT INTO channels (id, name) VALUES ('x', 'x'); ROLLBACK TO a; RELEASE a;",
        )
    })
    .await
    .expect("closure tx savepoints");
    // Expected failure: a SAVEPOINT issued in autocommit mode through
    // execute() does not survive to the next call (the implicit transaction
    // ends with the statement), so RELEASE fails. Workaround: use savepoints
    // only inside TenantDb::begin(TxMode::Write) / transaction().
    exec(&db, "SAVEPOINT outer_sp", tenant_params![]).await;
    let err = db
        .execute("RELEASE outer_sp", tenant_params![])
        .await
        .expect_err("savepoint does not span autocommit calls");
    assert!(err.to_string().contains("no such savepoint"), "{err}");
    exec(
        &db,
        "INSERT INTO channels (id, name) VALUES ('y', 'y')",
        tenant_params![],
    )
    .await;
    let rows = run(&db, "SELECT id FROM channels ORDER BY id", tenant_params![]).await;
    assert_eq!(texts(&rows, 0), ["y"], "actor stays usable afterwards");
}

// ------------------------------------------------------------------- raise

const RAISE_SQL: &str = "INSERT INTO ingress_owner_rejections (source_message_key, child_message_key) VALUES ('s', 'c')";
const RAISE_TEXT: &str = "waddle: owner rejection requires an undecided bound source";

#[tokio::test]
async fn raise_abort_message_preserved_autocommit() {
    let (_d, db) = fresh().await;
    let err = db
        .execute(RAISE_SQL, tenant_params![])
        .await
        .expect_err("trigger aborts");
    eprintln!("RAISE autocommit error: {}", err_text(&err));
    // Finding: the message text survives, but turso reports RAISE(ABORT) as a
    // plain SQL error (no "constraint" in the text), so TenantDbError
    // classifies it as `Sql`, not `Constraint`. Match on the `waddle:` prefix
    // in the message, not on the variant, when porting code that maps trigger
    // aborts (UNIQUE/FK/CHECK failures do classify as `Constraint`).
    assert!(matches!(err, TenantDbError::Sql(_)), "{err:?}");
    assert!(err.to_string().contains(RAISE_TEXT), "{err}");
}

#[tokio::test]
async fn raise_abort_message_preserved_in_interactive_tx_and_tx_stays_usable() {
    let (_d, db) = fresh().await;
    let mut tx = db.begin(TxMode::Write).await.expect("begin");
    let err = tx
        .execute(RAISE_SQL, tenant_params![])
        .await
        .expect_err("trigger aborts");
    eprintln!("RAISE tx error: {}", err_text(&err));
    assert!(err.to_string().contains(RAISE_TEXT), "{err}");
    // RAISE(ABORT) rolls back only the statement; the tx can continue.
    tx.execute(
        "INSERT INTO channels (id, name) VALUES ('after', 'a')",
        tenant_params![],
    )
    .await
    .expect("tx usable after statement abort");
    tx.commit().await.expect("commit");
    let rows = run(&db, "SELECT id FROM channels", tenant_params![]).await;
    assert_eq!(texts(&rows, 0), ["after"]);
}

#[tokio::test]
async fn raise_in_case_expression_trigger() {
    // pending_notification_recovery_allocate: SELECT CASE WHEN .. THEN RAISE(ABORT, ..) END
    let (_d, db) = fresh().await;
    exec(
        &db,
        "UPDATE pending_notification_recovery_counter SET last_ordinal = 9223372036854775807 WHERE singleton = 1",
        tenant_params![],
    )
    .await;
    let err = db
        .execute(
            "INSERT INTO pending_delivery (row_id, recipient_jid, original_receipt_at, payload_kind) VALUES ('r', 'u', 1, 'transient')",
            tenant_params![],
        )
        .await
        .expect_err("counter exhausted");
    assert!(
        err.to_string()
            .contains("pending recovery ordinal exhausted or counter missing"),
        "{err}"
    );
}

// ---------------------------------------------------------------- affinity

#[tokio::test]
async fn affinity_round_trips() {
    let (_d, db) = fresh().await;
    exec(
        &db,
        "CREATE TABLE aff (r REAL, i INTEGER, t TEXT, n NUMERIC, b BLOB)",
        tenant_params![],
    )
    .await;
    exec(
        &db,
        "INSERT INTO aff (r, i, t, n) VALUES (?1, ?2, ?3, ?4)",
        tenant_params![5_i64, "42", 7_i64, "3.0"],
    )
    .await;
    let rows = run(
        &db,
        "SELECT r, typeof(r), i, typeof(i), t, typeof(t), n, typeof(n) FROM aff",
        tenant_params![],
    )
    .await;
    let r = &rows[0];
    eprintln!("affinity row: {:?}", r.values());
    assert_eq!(r.text(1).expect("typeof r"), "real", "REAL col <- integer");
    assert_eq!(r.value(0), Some(&Value::Real(5.0)));
    assert_eq!(r.text(3).expect("typeof i"), "integer", "INTEGER <- '42'");
    assert_eq!(r.i64(2).expect("i"), 42);
    assert_eq!(r.text(5).expect("typeof t"), "text", "TEXT <- 7");
    assert_eq!(r.text(4).expect("t"), "7");
    assert_eq!(r.text(7).expect("typeof n"), "integer", "NUMERIC <- '3.0'");
    // Non-numeric text stays text in an INTEGER column.
    exec(&db, "DELETE FROM aff", tenant_params![]).await;
    exec(
        &db,
        "INSERT INTO aff (i) VALUES (?1)",
        tenant_params!["abc"],
    )
    .await;
    let rows = run(&db, "SELECT typeof(i) FROM aff", tenant_params![]).await;
    assert_eq!(rows[0].text(0).expect("typeof"), "text");
}

#[tokio::test]
async fn affinity_on_baseline_columns() {
    // INTEGER baseline column fed text numerals; the Row accessor type matters
    // because stores read these with i64().
    let (_d, db) = fresh().await;
    exec(
        &db,
        "INSERT INTO pending_delivery (row_id, recipient_jid, original_receipt_at, payload_kind) \
         VALUES ('r', 'u', ?1, 'transient')",
        tenant_params!["123"],
    )
    .await;
    let rows = run(
        &db,
        "SELECT original_receipt_at, typeof(original_receipt_at) FROM pending_delivery",
        tenant_params![],
    )
    .await;
    assert_eq!(rows[0].i64(0).expect("int"), 123);
    assert_eq!(rows[0].text(1).expect("type"), "integer");
}

// ------------------------------------------------------------ introspection

#[tokio::test]
async fn sqlite_master_and_sqlite_schema() {
    let (_d, db) = fresh().await;
    let rows = run(
        &db,
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'mam_messages'",
        tenant_params![],
    )
    .await;
    assert_eq!(rows[0].i64(0).expect("count"), 1);
    let rows = run(
        &db,
        "SELECT sql FROM sqlite_schema WHERE type = 'trigger' AND tbl_name = 'ingress_owner_rejections' ORDER BY name",
        tenant_params![],
    )
    .await;
    assert_eq!(rows.len(), 3);
    let rows = run(
        &db,
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name IN ('idx_pending_delivery_dedup')",
        tenant_params![],
    )
    .await;
    assert_eq!(rows[0].i64(0).expect("count"), 1);
}

#[tokio::test]
async fn pragma_table_info_table_valued() {
    let (_d, db) = fresh().await;
    let rows = run(
        &db,
        "SELECT name FROM pragma_table_info('mam_messages') WHERE name LIKE 'reply%' ORDER BY name",
        tenant_params![],
    )
    .await;
    assert_eq!(texts(&rows, 0), ["reply_to_id", "reply_to_jid"]);
    let rows = run(
        &db,
        "SELECT COUNT(*) FROM pragma_table_info('notification_outbox') WHERE name IN ('approved_payload_xml', 'approved_publish_options_xml')",
        tenant_params![],
    )
    .await;
    assert_eq!(rows[0].i64(0).expect("count"), 2);
}

#[tokio::test]
async fn pragma_table_list_table_valued() {
    // pending_delivery/database/ordered_claim.rs introspection guard.
    let (_d, db) = fresh().await;
    let rows = run(
        &db,
        "SELECT t.schema, t.name, t.type, t.wr FROM pragma_table_list('pending_delivery') t",
        tenant_params![],
    )
    .await;
    eprintln!("pragma_table_list: {rows:?}");
    assert_eq!(rows[0].text(0).expect("schema"), "main");
    assert_eq!(rows[0].text(2).expect("type"), "table");
}

#[tokio::test]
async fn pragma_index_list_info_xinfo_table_valued() {
    let (_d, db) = fresh().await;
    let rows = run(
        &db,
        "SELECT i.name FROM pragma_index_list('pending_delivery') i WHERE i.\"unique\" = 1 AND i.partial = 0",
        tenant_params![],
    )
    .await;
    assert!(!rows.is_empty());
    let rows = run(
        &db,
        "SELECT name FROM pragma_index_info('idx_pending_delivery_dedup') WHERE seqno = 0",
        tenant_params![],
    )
    .await;
    assert_eq!(texts(&rows, 0), ["recipient_jid"]);
    let rows = run(
        &db,
        "SELECT k.name, upper(k.coll) FROM pragma_index_xinfo('idx_pending_delivery_dedup') k WHERE k.seqno = 0 AND k.\"key\" = 1",
        tenant_params![],
    )
    .await;
    assert_eq!(rows[0].text(0).expect("name"), "recipient_jid");
}

#[tokio::test]
async fn pragma_table_valued_schema_argument_is_unsupported() {
    // Expected failure: the second `'main'` schema argument that
    // pending_delivery/database/ordered_claim.rs passes to pragma_index_list /
    // pragma_index_info / pragma_index_xinfo is a parse error in turso 0.8.4.
    // Workaround: drop the schema argument (tenant files have only `main`).
    let (_d, db) = fresh().await;
    for sql in [
        "SELECT i.name FROM pragma_index_list('pending_delivery', 'main') i",
        "SELECT name FROM pragma_index_info('idx_pending_delivery_dedup', 'main')",
        "SELECT name FROM pragma_index_xinfo('idx_pending_delivery_dedup', 'main')",
    ] {
        let err = db
            .query(sql, tenant_params![])
            .await
            .expect_err("schema argument");
        assert!(
            err.to_string()
                .contains("Schema argument is not supported yet"),
            "{sql}: {err}"
        );
    }
}

#[tokio::test]
async fn temp_sqlite_schema_is_queryable() {
    // pending_delivery/database/ordered_claim.rs: SELECT 1 FROM temp.sqlite_schema ..
    let (_d, db) = fresh().await;
    let rows = run(
        &db,
        "SELECT 1 FROM temp.sqlite_schema WHERE type = 'trigger' LIMIT 1",
        tenant_params![],
    )
    .await;
    assert!(rows.is_empty());
    let rows = run(
        &db,
        "SELECT COUNT(*) FROM temp.sqlite_master",
        tenant_params![],
    )
    .await;
    assert_eq!(rows[0].i64(0).expect("count"), 0);
}

// -------------------------------------------------------------- functions

#[tokio::test]
async fn datetime_strftime_and_blob_functions() {
    let (_d, db) = fresh().await;
    let rows = run(
        &db,
        "SELECT datetime('now'), strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), strftime('%s', 'now'), \
                datetime('2024-01-02 03:04:05', '+1 day'), unixepoch('2024-01-01')",
        tenant_params![],
    )
    .await;
    assert_eq!(rows[0].text(0).expect("datetime").len(), 19);
    assert!(rows[0].text(1).expect("strftime").ends_with('Z'));
    assert!(rows[0].text(2).expect("epoch").parse::<i64>().expect("int") > 1_700_000_000);
    assert_eq!(rows[0].text(3).expect("modifier"), "2024-01-03 03:04:05");
    assert_eq!(rows[0].i64(4).expect("unixepoch"), 1_704_067_200);
    let rows = run(
        &db,
        "SELECT CAST('héllo' AS BLOB), length(CAST('héllo' AS BLOB)), length('héllo'), \
                length(CAST(?1 AS BLOB)), hex(x'00ff'), typeof(CAST('a' AS BLOB))",
        tenant_params![vec![1_u8, 2, 3]],
    )
    .await;
    assert_eq!(rows[0].blob(0).expect("blob"), "héllo".as_bytes());
    assert_eq!(rows[0].i64(1).expect("byte length"), 6);
    assert_eq!(rows[0].i64(2).expect("char length"), 5);
    assert_eq!(rows[0].i64(3).expect("param blob length"), 3);
    assert_eq!(rows[0].text(4).expect("hex"), "00FF");
    assert_eq!(rows[0].text(5).expect("typeof"), "blob");
}

#[tokio::test]
async fn column_defaults_use_datetime_and_strftime() {
    // native_users.created_at DEFAULT (datetime('now')); ingress_* strftime default.
    let (_d, db) = fresh().await;
    exec(
        &db,
        "INSERT INTO native_users (username, domain, password_hash, salt, stored_key, server_key) \
         VALUES ('u', 'd', 'h', 's', x'00', x'00')",
        tenant_params![],
    )
    .await;
    seed_intent(&db, "{}").await;
    let rows = run(
        &db,
        "SELECT (SELECT created_at FROM native_users), (SELECT created_at FROM ingress_effect_intents)",
        tenant_params![],
    )
    .await;
    assert_eq!(rows[0].text(0).expect("datetime").len(), 19);
    assert!(rows[0].text(1).expect("strftime").ends_with('Z'));
}

// ----------------------------------------------------------- transactions

#[tokio::test]
async fn begin_immediate_inside_interactive_tx_fails_cleanly() {
    let (_d, db) = fresh().await;
    let mut tx = db.begin(TxMode::Write).await.expect("begin");
    tx.execute(
        "INSERT INTO channels (id, name) VALUES ('a', 'a')",
        tenant_params![],
    )
    .await
    .expect("insert");
    let err = tx
        .execute("BEGIN IMMEDIATE", tenant_params![])
        .await
        .expect_err("nested BEGIN IMMEDIATE");
    eprintln!("nested BEGIN IMMEDIATE error: {}", err_text(&err));
    // The failed statement must not break the surrounding transaction.
    tx.execute(
        "INSERT INTO channels (id, name) VALUES ('b', 'b')",
        tenant_params![],
    )
    .await
    .expect("tx still usable");
    tx.commit().await.expect("commit");
    let rows = run(&db, "SELECT id FROM channels ORDER BY id", tenant_params![]).await;
    assert_eq!(texts(&rows, 0), ["a", "b"]);
    // And the connection is back in autocommit.
    exec(
        &db,
        "INSERT INTO channels (id, name) VALUES ('c', 'c')",
        tenant_params![],
    )
    .await;
}

#[tokio::test]
async fn nested_begin_in_closure_transaction_fails_cleanly() {
    let (_d, db) = fresh().await;
    let result: Result<(), TenantDbError> = db
        .transaction(|tx| {
            tx.execute("BEGIN IMMEDIATE", tenant_params![])?;
            Ok(())
        })
        .await;
    let err = result.expect_err("nested begin");
    eprintln!("closure nested BEGIN error: {}", err_text(&err));
    exec(
        &db,
        "INSERT INTO channels (id, name) VALUES ('ok', 'ok')",
        tenant_params![],
    )
    .await;
}

#[tokio::test]
async fn pragma_foreign_keys_read_and_enforced() {
    let (_d, db) = fresh().await;
    let rows = run(&db, "PRAGMA foreign_keys", tenant_params![]).await;
    assert_eq!(rows[0].i64(0).expect("fk"), 1, "owner opens with FKs on");
    let err = db
        .execute(
            "INSERT INTO ingress_effect_intents (message_key, effect_ordinal, kind, semantic_identity_hash, payload_version, payload) \
             VALUES ('nope', '0', 1, ?1, 1, x'00')",
            tenant_params![vec![1_u8; 32]],
        )
        .await
        .expect_err("FK violation");
    assert!(matches!(err, TenantDbError::Constraint(_)), "{err:?}");
}

#[tokio::test]
async fn pragma_foreign_keys_can_be_toggled() {
    let (_d, db) = fresh().await;
    let off = db.query("PRAGMA foreign_keys = 0", tenant_params![]).await;
    eprintln!("PRAGMA foreign_keys = 0 -> {off:?}");
    let rows = run(&db, "PRAGMA foreign_keys", tenant_params![]).await;
    assert_eq!(rows[0].i64(0).expect("fk"), 0);
}

// ----------------------------------------------------------------- binding

async fn seed_inbox(db: &TenantDb, n: i64) {
    for i in 0..n {
        exec(
            db,
            "INSERT INTO inbox_entries (user_jid, partner_jid, kind, last_stanza_id, last_updated) \
             VALUES ('u', ?1, 'dm', 's', ?2)",
            tenant_params![format!("p{i:02}"), i],
        )
        .await;
    }
}

#[tokio::test]
async fn limit_offset_with_bound_params() {
    let (_d, db) = fresh().await;
    seed_inbox(&db, 10).await;
    let rows = run(
        &db,
        "SELECT partner_jid FROM inbox_entries ORDER BY partner_jid LIMIT ? OFFSET ?",
        tenant_params![3_i64, 4_i64],
    )
    .await;
    assert_eq!(texts(&rows, 0), ["p04", "p05", "p06"]);
    let rows = run(
        &db,
        "SELECT partner_jid FROM inbox_entries ORDER BY partner_jid LIMIT ?1 OFFSET ?2",
        tenant_params![2_i64, 8_i64],
    )
    .await;
    assert_eq!(texts(&rows, 0), ["p08", "p09"]);
}

#[tokio::test]
async fn param_style_question_mark() {
    let (_d, db) = fresh().await;
    seed_inbox(&db, 4).await;
    let rows = run(
        &db,
        "SELECT partner_jid FROM inbox_entries WHERE last_updated >= ? AND last_updated < ? ORDER BY 1",
        tenant_params![1_i64, 3_i64],
    )
    .await;
    assert_eq!(texts(&rows, 0), ["p01", "p02"]);
}

#[tokio::test]
async fn param_style_numbered_question_mark_with_reuse() {
    let (_d, db) = fresh().await;
    seed_inbox(&db, 4).await;
    let rows = run(
        &db,
        "SELECT partner_jid FROM inbox_entries WHERE last_updated = ?1 OR last_updated = ?1 + 2 ORDER BY 1",
        tenant_params![1_i64],
    )
    .await;
    assert_eq!(texts(&rows, 0), ["p01", "p03"]);
}

#[tokio::test]
async fn param_style_dollar_numbered() {
    let (_d, db) = fresh().await;
    seed_inbox(&db, 4).await;
    let res = db
        .query(
            "SELECT partner_jid FROM inbox_entries WHERE last_updated = $1 OR last_updated = $1 + 2 ORDER BY 1",
            tenant_params![1_i64],
        )
        .await;
    eprintln!("$1 result: {res:?}");
    let rows = res.expect("$1");
    assert_eq!(texts(&rows, 0), ["p01", "p03"]);
}

#[tokio::test]
async fn param_style_named_colon() {
    let (_d, db) = fresh().await;
    seed_inbox(&db, 4).await;
    let res = db
        .query(
            "SELECT partner_jid FROM inbox_entries WHERE last_updated = :a ORDER BY 1",
            tenant_params![1_i64],
        )
        .await;
    eprintln!(":name positional result: {res:?}");
    let rows = res.expect(":name");
    assert_eq!(texts(&rows, 0), ["p01"]);
}

#[tokio::test]
async fn param_style_at_named() {
    let (_d, db) = fresh().await;
    seed_inbox(&db, 4).await;
    let res = db
        .query(
            "SELECT partner_jid FROM inbox_entries WHERE last_updated = @a ORDER BY 1",
            tenant_params![1_i64],
        )
        .await;
    eprintln!("@name positional result: {res:?}");
    let rows = res.expect("@name");
    assert_eq!(texts(&rows, 0), ["p01"]);
}

// -------------------------------------------------------------- large data

#[tokio::test]
async fn one_mebibyte_text_and_blob_round_trip() {
    let (_d, db) = fresh().await;
    exec(
        &db,
        "CREATE TABLE big (id INTEGER PRIMARY KEY, t TEXT, b BLOB)",
        tenant_params![],
    )
    .await;
    // 1 MiB of text ("waddle-é" is 9 bytes) and exactly 1 MiB of blob.
    let text: String = "waddle-é".repeat(116_508);
    let blob: Vec<u8> = (0..1_048_576_u32)
        .map(|i| u8::try_from(i % 251).unwrap_or(0))
        .collect();
    exec(
        &db,
        "INSERT INTO big (id, t, b) VALUES (1, ?1, ?2)",
        tenant_params![text.clone(), blob.clone()],
    )
    .await;
    let rows = run(
        &db,
        "SELECT t, b, length(CAST(t AS BLOB)), length(b) FROM big",
        tenant_params![],
    )
    .await;
    assert_eq!(rows[0].text(0).expect("t"), text);
    assert_eq!(rows[0].blob(1).expect("b"), blob);
    assert_eq!(
        usize::try_from(rows[0].i64(2).expect("tl")).expect("usize"),
        text.len()
    );
    assert_eq!(rows[0].i64(3).expect("bl"), 1_048_576);
    // Same through an interactive transaction, into a real baseline column.
    let mut tx = db.begin(TxMode::Write).await.expect("begin");
    tx.execute(
        "INSERT INTO mam_messages (id, room_jid, timestamp, from_jid, to_jid, stanza_xml, archive_seq) \
         VALUES ('big', 'r', '1', 'a', 'b', ?1, 1)",
        tenant_params![text.clone()],
    )
    .await
    .expect("insert big in tx");
    tx.commit().await.expect("commit");
    let rows = run(
        &db,
        "SELECT stanza_xml FROM mam_messages WHERE id = 'big'",
        tenant_params![],
    )
    .await;
    assert_eq!(rows[0].text(0).expect("xml"), text);
}

// ---------------------------------------------------------------- aggregates

#[tokio::test]
async fn count_group_by_having() {
    let (_d, db) = fresh().await;
    seed_mam(
        &db,
        &[
            ("1", "a", "1", None),
            ("2", "a", "2", None),
            ("3", "a", "3", None),
            ("4", "b", "4", None),
            ("5", "c", "5", None),
            ("6", "c", "6", None),
        ],
    )
    .await;
    let rows = run(
        &db,
        "SELECT room_jid, COUNT(*) AS n FROM mam_messages GROUP BY room_jid HAVING COUNT(*) >= ? ORDER BY n DESC, room_jid",
        tenant_params![2_i64],
    )
    .await;
    assert_eq!(texts(&rows, 0), ["a", "c"]);
    assert_eq!(rows[0].i64(1).expect("n"), 3);
    let rows = run(
        &db,
        "SELECT COUNT(*), COUNT(DISTINCT room_jid), SUM(archive_seq) FROM mam_messages",
        tenant_params![],
    )
    .await;
    assert_eq!(rows[0].i64(0).expect("count"), 6);
    assert_eq!(rows[0].i64(1).expect("distinct"), 3);
}

// --------------------------------------------------------------------- ddl

#[tokio::test]
async fn create_index_on_baseline_inside_transaction() {
    let (_d, db) = fresh().await;
    let mut tx = db.begin(TxMode::Write).await.expect("begin");
    tx.execute(
        "CREATE INDEX idx_compat_mam_from ON mam_messages (from_jid, timestamp)",
        tenant_params![],
    )
    .await
    .expect("create index in tx");
    tx.execute(
        "CREATE UNIQUE INDEX idx_compat_partial ON mam_messages (room_jid, origin_id) WHERE origin_id IS NOT NULL",
        tenant_params![],
    )
    .await
    .expect("create partial unique index in tx");
    tx.commit().await.expect("commit");
    let rows = run(
        &db,
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name LIKE 'idx_compat_%'",
        tenant_params![],
    )
    .await;
    assert_eq!(rows[0].i64(0).expect("count"), 2);
    // A rolled-back CREATE INDEX leaves nothing behind.
    let mut tx = db.begin(TxMode::Write).await.expect("begin");
    tx.execute(
        "CREATE INDEX idx_compat_rolled_back ON mam_messages (to_jid)",
        tenant_params![],
    )
    .await
    .expect("create index");
    tx.rollback().await.expect("rollback");
    let rows = run(
        &db,
        "SELECT COUNT(*) FROM sqlite_master WHERE name = 'idx_compat_rolled_back'",
        tenant_params![],
    )
    .await;
    assert_eq!(rows[0].i64(0).expect("count"), 0);
}

#[tokio::test]
async fn alter_table_add_column() {
    let (_d, db) = fresh().await;
    exec(
        &db,
        "ALTER TABLE channels ADD COLUMN compat_note TEXT",
        tenant_params![],
    )
    .await;
    exec(
        &db,
        "ALTER TABLE channels ADD COLUMN compat_n INTEGER NOT NULL DEFAULT 7",
        tenant_params![],
    )
    .await;
    exec(
        &db,
        "INSERT INTO channels (id, name, compat_note) VALUES ('c', 'n', 'hi')",
        tenant_params![],
    )
    .await;
    let rows = run(
        &db,
        "SELECT compat_note, compat_n FROM channels",
        tenant_params![],
    )
    .await;
    assert_eq!(rows[0].text(0).expect("note"), "hi");
    assert_eq!(rows[0].i64(1).expect("n"), 7);
    // Inside an interactive transaction too.
    let mut tx = db.begin(TxMode::Write).await.expect("begin");
    tx.execute(
        "ALTER TABLE channels ADD COLUMN compat_tx TEXT",
        tenant_params![],
    )
    .await
    .expect("alter in tx");
    tx.commit().await.expect("commit");
}

#[tokio::test]
async fn explain_query_plan_parses() {
    let (_d, db) = fresh().await;
    let res = db
        .query(
            "EXPLAIN QUERY PLAN SELECT * FROM mam_messages WHERE room_jid = ?1",
            tenant_params!["r"],
        )
        .await;
    eprintln!("EXPLAIN QUERY PLAN: {res:?}");
    let rows = res.expect("explain query plan");
    assert!(!rows.is_empty());
}
