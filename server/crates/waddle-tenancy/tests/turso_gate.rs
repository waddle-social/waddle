//! ADR 0022 PR 0 gate: can `turso` host Waddle's schema as a per-tenant DB?
//!
//! Every test is `#[ignore]` so normal CI stays cheap. Run with:
//!
//! ```text
//! cargo test -p waddle-tenancy --test turso_gate --release -- --ignored --nocapture --test-threads=1
//! ```
//!
//! Each check prints `GATE|<id>|PASS|FAIL|INFO|<detail>` lines.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::Mutex;
use turso::{Builder, Connection, Database};

const SCHEMA_FILES: &[(&str, &str)] = &[
    ("v1", include_str!("../../waddle-server/sql/v1/sqlite.sql")),
    ("v2", include_str!("../../waddle-server/sql/v2/sqlite.sql")),
    ("v3", include_str!("../../waddle-server/sql/v3/sqlite.sql")),
    (
        "2026",
        include_str!("../../waddle-server/sql/migrations/2026_xmpp_oauth_grants.sqlite.sql"),
    ),
    (
        "2027",
        include_str!("../../waddle-server/sql/migrations/2027_pubsub_roster_groups.sqlite.sql"),
    ),
    (
        "2028",
        include_str!("../../waddle-server/sql/migrations/2028_pubsub_item_expire.sqlite.sql"),
    ),
    (
        "2029",
        include_str!("../../waddle-server/sql/migrations/2029_entity_caps.sqlite.sql"),
    ),
];

fn report(id: &str, verdict: &str, detail: impl std::fmt::Display) {
    println!("GATE|{id}|{verdict}|{detail}");
}

/// Splits SQL text into statements. Understands `'..'`/`".."` strings, `--` and
/// `/* */` comments, and `CREATE TRIGGER ... BEGIN ...; END;` bodies.
fn split_statements(sql: &str) -> Vec<String> {
    let chars: Vec<char> = sql.chars().collect();
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut i = 0;
    let mut last_word = String::new();
    let mut word = String::new();
    let mut in_trigger = false;
    let mut seen_begin = false;
    let mut case_depth = 0i32;
    while i < chars.len() {
        let c = chars[i];
        let flush_word = |word: &mut String,
                          last: &mut String,
                          in_trigger: &mut bool,
                          seen_begin: &mut bool,
                          case_depth: &mut i32,
                          cur: &str| {
            if !word.is_empty() {
                let w = word.to_ascii_uppercase();
                if w == "TRIGGER" && cur.trim_start().to_ascii_uppercase().starts_with("CREATE") {
                    *in_trigger = true;
                    *seen_begin = false;
                }
                if *in_trigger && w == "BEGIN" {
                    *seen_begin = true;
                }
                if w == "CASE" {
                    *case_depth += 1;
                }
                if w == "END" && *case_depth > 0 {
                    *case_depth -= 1;
                    *last = "CASE_END".to_owned();
                    word.clear();
                    return;
                }
                *last = w;
                word.clear();
            }
        };
        match c {
            '-' if chars.get(i + 1) == Some(&'-') => {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
                continue;
            }
            '/' if chars.get(i + 1) == Some(&'*') => {
                i += 2;
                while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                    i += 1;
                }
                i += 2;
                continue;
            }
            '\'' | '"' => {
                flush_word(
                    &mut word,
                    &mut last_word,
                    &mut in_trigger,
                    &mut seen_begin,
                    &mut case_depth,
                    &cur,
                );
                cur.push(c);
                i += 1;
                while i < chars.len() {
                    cur.push(chars[i]);
                    if chars[i] == c {
                        if chars.get(i + 1) == Some(&c) {
                            cur.push(c);
                            i += 2;
                            continue;
                        }
                        break;
                    }
                    i += 1;
                }
                i += 1;
                continue;
            }
            ';' => {
                flush_word(
                    &mut word,
                    &mut last_word,
                    &mut in_trigger,
                    &mut seen_begin,
                    &mut case_depth,
                    &cur,
                );
                let ends = !in_trigger || (seen_begin && last_word == "END");
                if ends {
                    let s = cur.trim().to_owned();
                    if !s.is_empty() {
                        out.push(s);
                    }
                    cur.clear();
                    in_trigger = false;
                    seen_begin = false;
                    last_word.clear();
                } else {
                    cur.push(c);
                }
            }
            c if c.is_alphanumeric() || c == '_' => {
                word.push(c);
                cur.push(c);
            }
            _ => {
                flush_word(
                    &mut word,
                    &mut last_word,
                    &mut in_trigger,
                    &mut seen_begin,
                    &mut case_depth,
                    &cur,
                );
                cur.push(c);
            }
        }
        i += 1;
    }
    let s = cur.trim().to_owned();
    if !s.is_empty() {
        out.push(s);
    }
    out
}

/// `execute` rejects statements that return rows (SELECT, RETURNING); use `query` for those.
async fn run(conn: &Connection, sql: &str) -> Result<(), turso::Error> {
    let u = sql.trim_start().to_ascii_uppercase();
    if u.starts_with("SELECT") || u.starts_with("PRAGMA") || u.contains(" RETURNING ") {
        let mut rows = conn.query(sql, ()).await?;
        while rows.next().await?.is_some() {}
        Ok(())
    } else {
        conn.execute(sql, ()).await.map(|_| ())
    }
}

async fn open(path: &std::path::Path) -> (Database, Connection) {
    let db = Builder::new_local(path.to_str().unwrap())
        .build()
        .await
        .expect("open");
    let conn = db.connect().expect("connect");
    (db, conn)
}

fn category(err: &str) -> &'static str {
    let e = err.to_ascii_lowercase();
    if e.contains("trigger") {
        "trigger"
    } else if e.contains("index") {
        "index"
    } else if e.contains("alter") || e.contains("rename") {
        "alter"
    } else if e.contains("not supported")
        || e.contains("unsupported")
        || e.contains("not implemented")
    {
        "unsupported-feature"
    } else if e.contains("parse") || e.contains("syntax") {
        "parse/syntax"
    } else {
        "other"
    }
}

/// Applies all schema files statement by statement. Returns (applied, failures).
async fn apply_schema(conn: &Connection, verbose: bool) -> (usize, Vec<(String, String, String)>) {
    let mut ok = 0;
    let mut fails = Vec::new();
    for (name, sql) in SCHEMA_FILES {
        for stmt in split_statements(sql) {
            match run(conn, &stmt).await {
                Ok(_) => ok += 1,
                Err(e) => {
                    if verbose {
                        let head: String = stmt
                            .chars()
                            .take(110)
                            .collect::<String>()
                            .replace('\n', " ");
                        fails.push(((*name).to_owned(), head, e.to_string()));
                    } else {
                        fails.push(((*name).to_owned(), String::new(), e.to_string()));
                    }
                }
            }
        }
    }
    (ok, fails)
}

async fn scalar_i64(conn: &Connection, sql: &str) -> Result<i64, String> {
    let mut rows = conn.query(sql, ()).await.map_err(|e| e.to_string())?;
    let row = rows
        .next()
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "no row".to_owned())?;
    row.get::<i64>(0).map_err(|e| e.to_string())
}

async fn check(
    id: &str,
    conn: &Connection,
    setup: &[&str],
    expect_err: Option<&str>,
    probe: &str,
    expect: i64,
) {
    for s in setup {
        if let Err(e) = run(conn, s).await {
            if expect_err.is_some() && *s == *setup.last().unwrap() {
                let m = e.to_string();
                if m.contains(expect_err.unwrap()) {
                    report(id, "PASS", format!("rejected as expected: {m}"));
                    return;
                }
                report(id, "FAIL", format!("wrong error: {m}"));
                return;
            }
            report(id, "FAIL", format!("setup `{s}`: {e}"));
            return;
        }
    }
    if let Some(msg) = expect_err {
        report(
            id,
            "FAIL",
            format!("statement unexpectedly succeeded (wanted '{msg}')"),
        );
        return;
    }
    match scalar_i64(conn, probe).await {
        Ok(v) if v == expect => report(id, "PASS", format!("{probe} = {v}")),
        Ok(v) => report(id, "FAIL", format!("{probe} = {v}, wanted {expect}")),
        Err(e) => report(id, "FAIL", format!("probe `{probe}`: {e}")),
    }
}

// ---------------------------------------------------------------- (1) schema

#[tokio::test]
#[ignore = "ADR 0022 gate; run explicitly"]
async fn gate1_schema_and_features() {
    let dir = tempfile::tempdir().unwrap();
    let (_db, conn) = open(&dir.path().join("schema.db")).await;
    let _ = conn.pragma_update("journal_mode", "WAL").await;
    let _ = conn.pragma_update("foreign_keys", "ON").await;

    let t = Instant::now();
    let (ok, fails) = apply_schema(&conn, true).await;
    let total = ok + fails.len();
    report(
        "1.schema",
        if fails.is_empty() { "PASS" } else { "FAIL" },
        format!(
            "{ok}/{total} statements applied in {:?}; {} failures",
            t.elapsed(),
            fails.len()
        ),
    );
    for (i, (file, head, err)) in fails.iter().enumerate() {
        report(
            "1.schema.fail",
            "FAIL",
            format!(
                "#{} [{file}] category={} stmt=`{head}` err={err}",
                i + 1,
                category(err)
            ),
        );
    }
    // Which objects exist afterwards.
    for (what, q) in [
        (
            "tables",
            "SELECT count(*) FROM sqlite_schema WHERE type='table'",
        ),
        (
            "indexes",
            "SELECT count(*) FROM sqlite_schema WHERE type='index'",
        ),
        (
            "partial indexes",
            "SELECT count(*) FROM sqlite_schema WHERE type='index' AND sql LIKE '% WHERE %'",
        ),
        (
            "triggers",
            "SELECT count(*) FROM sqlite_schema WHERE type='trigger'",
        ),
    ] {
        match scalar_i64(&conn, q).await {
            Ok(n) => report("1.schema.objects", "INFO", format!("{what}={n}")),
            Err(e) => report("1.schema.objects", "FAIL", format!("{what}: {e}")),
        }
    }

    // Feature micro-checks on a fresh DB so they are independent of schema failures.
    let (_db2, c) = open(&dir.path().join("features.db")).await;
    let _ = c.pragma_update("foreign_keys", "ON").await;

    check("1.trigger_before_update_raise_abort", &c,
        &["CREATE TABLE t1(id INTEGER PRIMARY KEY, v INTEGER)",
          "CREATE TRIGGER t1_mono BEFORE UPDATE OF v ON t1 WHEN NEW.v < OLD.v BEGIN SELECT RAISE(ABORT, 'no rewind'); END",
          "INSERT INTO t1 VALUES (1, 5)",
          "UPDATE t1 SET v = 1 WHERE id = 1"],
        Some("no rewind"), "", 0).await;
    check("1.trigger_after_insert_updates", &c,
        &["CREATE TABLE t2(id INTEGER PRIMARY KEY, n INTEGER)",
          "CREATE TABLE t2c(k INTEGER PRIMARY KEY, last INTEGER)",
          "INSERT INTO t2c VALUES (1, 0)",
          "CREATE TRIGGER t2_ai AFTER INSERT ON t2 BEGIN UPDATE t2c SET last = last + 1 WHERE k = 1; END",
          "INSERT INTO t2 VALUES (1, 1)", "INSERT INTO t2 VALUES (2, 1)"],
        None, "SELECT last FROM t2c", 2).await;
    check(
        "1.partial_index",
        &c,
        &[
            "CREATE TABLE t3(id INTEGER PRIMARY KEY, st TEXT, k TEXT)",
            "CREATE UNIQUE INDEX t3_live ON t3(k) WHERE st = 'live'",
            "INSERT INTO t3 VALUES (1,'live','a')",
            "INSERT INTO t3 VALUES (2,'dead','a')",
            "INSERT INTO t3 VALUES (3,'dead','a')",
        ],
        None,
        "SELECT count(*) FROM t3",
        3,
    )
    .await;
    check(
        "1.partial_unique_enforced",
        &c,
        &[
            "CREATE TABLE t3b(id INTEGER PRIMARY KEY, st TEXT, k TEXT)",
            "CREATE UNIQUE INDEX t3b_live ON t3b(k) WHERE st = 'live'",
            "INSERT INTO t3b VALUES (1,'live','a')",
            "INSERT INTO t3b VALUES (2,'live','a')",
        ],
        Some("UNIQUE"),
        "",
        0,
    )
    .await;
    check("1.fk_on_delete_cascade", &c,
        &["CREATE TABLE p(id INTEGER PRIMARY KEY)",
          "CREATE TABLE ch(id INTEGER PRIMARY KEY, pid INTEGER NOT NULL REFERENCES p(id) ON DELETE CASCADE)",
          "INSERT INTO p VALUES (1)", "INSERT INTO ch VALUES (1,1),(2,1)", "DELETE FROM p WHERE id = 1"],
        None, "SELECT count(*) FROM ch", 0).await;
    check(
        "1.fk_violation_rejected",
        &c,
        &[
            "CREATE TABLE p2(id INTEGER PRIMARY KEY)",
            "CREATE TABLE ch2(id INTEGER PRIMARY KEY, pid INTEGER NOT NULL REFERENCES p2(id))",
            "INSERT INTO ch2 VALUES (1, 99)",
        ],
        Some("FOREIGN"),
        "",
        0,
    )
    .await;
    check(
        "1.autoincrement_no_reuse",
        &c,
        &[
            "CREATE TABLE ai(id INTEGER PRIMARY KEY AUTOINCREMENT, v TEXT)",
            "INSERT INTO ai(v) VALUES ('a'),('b')",
            "DELETE FROM ai WHERE id = 2",
            "INSERT INTO ai(v) VALUES ('c')",
        ],
        None,
        "SELECT max(id) FROM ai",
        3,
    )
    .await;
    check(
        "1.main_qualified_names",
        &c,
        &[
            "CREATE TABLE main.mq(id INTEGER PRIMARY KEY, v TEXT)",
            "INSERT INTO main.mq VALUES (1,'x')",
            "CREATE INDEX main.mq_v ON mq(v)",
            "UPDATE main.mq SET v='y' WHERE id=1",
        ],
        None,
        "SELECT count(*) FROM main.mq WHERE v='y'",
        1,
    )
    .await;
    check(
        "1.savepoint_release",
        &c,
        &[
            "CREATE TABLE sp(id INTEGER PRIMARY KEY)",
            "BEGIN",
            "INSERT INTO sp VALUES (1)",
            "SAVEPOINT a",
            "INSERT INTO sp VALUES (2)",
            "ROLLBACK TO a",
            "RELEASE a",
            "COMMIT",
        ],
        None,
        "SELECT count(*) FROM sp",
        1,
    )
    .await;
    check(
        "1.savepoint_outside_tx",
        &c,
        &[
            "CREATE TABLE sp2(id INTEGER PRIMARY KEY)",
            "SAVEPOINT b",
            "INSERT INTO sp2 VALUES (1)",
            "RELEASE b",
        ],
        None,
        "SELECT count(*) FROM sp2",
        1,
    )
    .await;
    check(
        "1.alter_rename_table",
        &c,
        &[
            "CREATE TABLE r1(id INTEGER PRIMARY KEY)",
            "INSERT INTO r1 VALUES (1)",
            "ALTER TABLE r1 RENAME TO r2",
        ],
        None,
        "SELECT count(*) FROM r2",
        1,
    )
    .await;
    check(
        "1.alter_add_column",
        &c,
        &[
            "CREATE TABLE r3(id INTEGER PRIMARY KEY)",
            "ALTER TABLE r3 ADD COLUMN x TEXT DEFAULT 'd'",
            "INSERT INTO r3(id) VALUES (1)",
        ],
        None,
        "SELECT count(*) FROM r3 WHERE x='d'",
        1,
    )
    .await;
    check(
        "1.upsert_on_conflict",
        &c,
        &[
            "CREATE TABLE up(id INTEGER PRIMARY KEY, n INTEGER)",
            "INSERT INTO up VALUES (1,1)",
            "INSERT INTO up VALUES (1,5) ON CONFLICT(id) DO UPDATE SET n = excluded.n + n",
        ],
        None,
        "SELECT n FROM up WHERE id=1",
        6,
    )
    .await;
    check(
        "1.returning",
        &c,
        &[
            "CREATE TABLE rt(id INTEGER PRIMARY KEY, v TEXT)",
            "INSERT INTO rt(v) VALUES ('a') RETURNING id",
        ],
        None,
        "SELECT count(*) FROM rt",
        1,
    )
    .await;
}

// ---------------------------------------------------------------- (2) checkpoint

#[tokio::test]
#[ignore = "ADR 0022 gate; run explicitly"]
async fn gate2_wal_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ckpt.db");
    let (_db, conn) = open(&path).await;
    let _ = conn.pragma_update("journal_mode", "WAL").await;
    conn.execute("CREATE TABLE c(id INTEGER PRIMARY KEY, v TEXT)", ())
        .await
        .unwrap();
    for i in 0..200 {
        conn.execute(
            "INSERT INTO c(v) VALUES (?1)",
            (format!("{i}-{}", "x".repeat(2000)),),
        )
        .await
        .unwrap();
    }
    let wal = path.with_extension("db-wal");
    report(
        "2.wal_size_before",
        "INFO",
        format!("{:?} bytes", std::fs::metadata(&wal).map(|m| m.len())),
    );

    // As used by turso_store.rs.
    let r = conn.pragma_update("wal_checkpoint", "TRUNCATE").await;
    report(
        "2.pragma_update(wal_checkpoint,TRUNCATE)",
        if r.is_ok() { "PASS" } else { "FAIL" },
        format!("{r:?}"),
    );
    report(
        "2.wal_size_after_TRUNCATE",
        "INFO",
        format!("{:?} bytes", std::fs::metadata(&wal).map(|m| m.len())),
    );
    report(
        "2.cacheflush",
        if conn.cacheflush().is_ok() {
            "PASS"
        } else {
            "FAIL"
        },
        "",
    );

    for sql in [
        "PRAGMA wal_checkpoint",
        "PRAGMA wal_checkpoint(PASSIVE)",
        "PRAGMA wal_checkpoint(FULL)",
        "PRAGMA wal_checkpoint(RESTART)",
        "PRAGMA wal_checkpoint(TRUNCATE)",
    ] {
        conn.execute("INSERT INTO c(v) VALUES ('more')", ())
            .await
            .unwrap();
        match conn.query(sql, ()).await {
            Ok(mut rows) => {
                let mut cols = Vec::new();
                if let Ok(Some(row)) = rows.next().await {
                    for i in 0..3 {
                        cols.push(format!("{:?}", row.get_value(i).ok()));
                    }
                }
                report(&format!("2.{sql}"), "PASS", format!("row={cols:?}"));
            }
            Err(e) => report(&format!("2.{sql}"), "FAIL", e),
        }
    }
    // Reopen after checkpoint: durability.
    drop(conn);
    drop(_db);
    let (_d2, c2) = open(&path).await;
    match scalar_i64(&c2, "SELECT count(*) FROM c").await {
        Ok(n) => report(
            "2.reopen_row_count",
            if n == 205 { "PASS" } else { "FAIL" },
            format!("{n} (want 205)"),
        ),
        Err(e) => report("2.reopen_row_count", "FAIL", e),
    }
}

// ---------------------------------------------------------------- (3) cancellation

#[tokio::test]
#[ignore = "ADR 0022 gate; run explicitly"]
async fn gate3_cancellation_safety() {
    let dir = tempfile::tempdir().unwrap();
    let (_db, conn) = open(&dir.path().join("cancel.db")).await;
    let _ = conn.pragma_update("journal_mode", "WAL").await;
    conn.execute("CREATE TABLE k(id INTEGER PRIMARY KEY, v TEXT)", ())
        .await
        .unwrap();
    let shared = Arc::new(Mutex::new(conn));

    // A "handler" that opens a write tx, then awaits something slow before commit.
    let s2 = shared.clone();
    let handler = async move {
        let c = s2.lock().await;
        c.execute("BEGIN IMMEDIATE", ()).await.unwrap();
        c.execute("INSERT INTO k(v) VALUES ('from-cancelled-handler')", ())
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_secs(5)).await; // cancelled here
        c.execute("COMMIT", ()).await.unwrap();
    };
    let r = tokio::time::timeout(Duration::from_millis(100), handler).await;
    report(
        "3.handler_cancelled_mid_tx",
        if r.is_err() { "PASS" } else { "FAIL" },
        "future dropped by timeout (guard released, no ROLLBACK issued)",
    );

    // Next user of the shared connection.
    let c = tokio::time::timeout(Duration::from_secs(2), shared.lock()).await;
    let Ok(c) = c else {
        report("3.next_user_lock", "FAIL", "mutex still held after drop");
        return;
    };
    report("3.next_user_lock", "PASS", "mutex released on drop");
    report(
        "3.next_user_is_autocommit",
        "INFO",
        format!("conn.is_autocommit() = {:?}", c.is_autocommit()),
    );
    match scalar_i64(&c, "SELECT count(*) FROM k").await {
        Ok(n) => report(
            "3.next_user_sees_uncommitted_row",
            if n == 1 { "FAIL" } else { "PASS" },
            format!("count(*)={n} (1 means dirty tx leaked to next user)"),
        ),
        Err(e) => report("3.next_user_read", "FAIL", e),
    }
    match c.execute("BEGIN IMMEDIATE", ()).await {
        Ok(_) => report(
            "3.next_user_begin_immediate",
            "PASS",
            "BEGIN accepted (tx was rolled back/reset)",
        ),
        Err(e) => report(
            "3.next_user_begin_immediate",
            "FAIL",
            format!("{e} <- connection poisoned: stale tx inherited"),
        ),
    }
    let ins = c.execute("INSERT INTO k(v) VALUES ('next-user')", ()).await;
    report(
        "3.next_user_insert",
        if ins.is_ok() { "INFO" } else { "FAIL" },
        format!("{ins:?}"),
    );
    let cm = c.execute("COMMIT", ()).await;
    report("3.next_user_commit", "INFO", format!("{cm:?}"));
    match scalar_i64(
        &c,
        "SELECT count(*) FROM k WHERE v='from-cancelled-handler'",
    )
    .await
    {
        Ok(n) => report(
            "3.cancelled_row_persisted_after_next_commit",
            if n == 0 { "PASS" } else { "FAIL" },
            format!(
                "{n} (>0 means cancelled handler's write was committed by next user: data corruption)"
            ),
        ),
        Err(e) => report("3.final_read", "FAIL", e),
    }
    let rb = c.execute("ROLLBACK", ()).await;
    report(
        "3.explicit_rollback_recovers",
        "INFO",
        format!("{rb:?}, autocommit now {:?}", c.is_autocommit()),
    );
    drop(c);

    // Cancellation inside a single execute(): does the future ever yield?
    let s3 = shared.clone();
    let big = async move {
        let c = s3.lock().await;
        c.execute("BEGIN", ()).await.unwrap();
        for i in 0..2000 {
            c.execute("INSERT INTO k(v) VALUES (?1)", (format!("{i}"),))
                .await
                .unwrap();
        }
        c.execute("COMMIT", ()).await.unwrap();
    };
    let r = tokio::time::timeout(Duration::from_micros(1), big).await;
    report(
        "3.timeout_fires_inside_execute_loop",
        "INFO",
        format!(
            "timed out = {} (false => execute never yields, so a timeout cannot interrupt it)",
            r.is_err()
        ),
    );
}

// ---------------------------------------------------------------- (4) blocking

#[tokio::test(flavor = "current_thread")]
#[ignore = "ADR 0022 gate; run explicitly"]
async fn gate4_blocking_behavior() {
    let dir = tempfile::tempdir().unwrap();
    let (_db, conn) = open(&dir.path().join("block.db")).await;
    let _ = conn.pragma_update("journal_mode", "WAL").await;
    let (_, fails) = apply_schema(&conn, false).await;
    report(
        "4.schema",
        "INFO",
        format!("{} schema failures (ignored for this test)", fails.len()),
    );

    let max_gap = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let ticks = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let (mg, tk) = (max_gap.clone(), ticks.clone());
    let ticker = tokio::spawn(async move {
        let mut last = Instant::now();
        loop {
            tokio::time::sleep(Duration::from_millis(1)).await;
            let now = Instant::now();
            let gap = now.duration_since(last).as_micros() as u64;
            mg.fetch_max(gap, std::sync::atomic::Ordering::Relaxed);
            tk.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            last = now;
        }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    // Baseline gap.
    let base = max_gap.swap(0, std::sync::atomic::Ordering::Relaxed);
    report(
        "4.baseline_tick_gap",
        "INFO",
        format!("max gap {base}us on idle runtime (1ms ticker)"),
    );

    let body = "x".repeat(4096);
    let mut max_call = Duration::ZERO;
    let t_all = Instant::now();
    conn.execute("BEGIN", ()).await.unwrap();
    for i in 0..20_000 {
        let t = Instant::now();
        conn.execute(
            "INSERT INTO mam_messages(id,room_jid,timestamp,from_jid,to_jid,body,message_type,stanza_xml,archive_seq) VALUES (?1,'r@x','2026-01-01T00:00:00Z','a@x','b@x',?2,'normal',?2,?3)",
            (format!("id-{i}"), body.clone(), i as i64),
        )
        .await
        .unwrap();
        max_call = max_call.max(t.elapsed());
        if i % 50 == 0 {
            tokio::task::yield_now().await; // give the ticker a chance between calls
        }
    }
    let t = Instant::now();
    conn.execute("COMMIT", ()).await.unwrap();
    let commit = t.elapsed();
    tokio::time::sleep(Duration::from_millis(20)).await;
    let gap_big = max_gap.swap(0, std::sync::atomic::Ordering::Relaxed);
    report(
        "4.bulk_insert_20k_x_8KB",
        "INFO",
        format!(
            "total {:?}, longest single execute {:?}, COMMIT {:?}",
            t_all.elapsed(),
            max_call,
            commit
        ),
    );
    report(
        "4.runtime_starved_during_calls",
        if gap_big > 20_000 { "FAIL" } else { "PASS" },
        format!(
            "max ticker gap {gap_big}us (single-thread runtime; gap ~= longest sync call means turso blocks the worker)"
        ),
    );

    // Commit with fsync, many small txs, ticker watch.
    let mut worst = Duration::ZERO;
    max_gap.store(0, std::sync::atomic::Ordering::Relaxed);
    for i in 0..200 {
        let t = Instant::now();
        conn.execute("BEGIN IMMEDIATE", ()).await.unwrap();
        conn.execute("INSERT INTO mam_messages(id,room_jid,timestamp,from_jid,to_jid,message_type,archive_seq) VALUES (?1,'r@x','t','a','b','normal',?2)", (format!("c-{i}"), 100_000 + i as i64)).await.unwrap();
        conn.execute("COMMIT", ()).await.unwrap();
        worst = worst.max(t.elapsed());
        tokio::task::yield_now().await;
    }
    tokio::time::sleep(Duration::from_millis(20)).await;
    let gap_small = max_gap.swap(0, std::sync::atomic::Ordering::Relaxed);
    report(
        "4.small_commits_200",
        "INFO",
        format!("worst tx {worst:?}, max ticker gap {gap_small}us"),
    );

    let t = Instant::now();
    let _ = conn.pragma_update("wal_checkpoint", "TRUNCATE").await;
    let ck = t.elapsed();
    tokio::time::sleep(Duration::from_millis(20)).await;
    let gap_ck = max_gap.swap(0, std::sync::atomic::Ordering::Relaxed);
    report(
        "4.checkpoint_after_80MB_wal",
        "INFO",
        format!("TRUNCATE checkpoint took {ck:?}; max ticker gap {gap_ck}us"),
    );
    ticker.abort();
}

// ---------------------------------------------------------------- (5) write bench

#[tokio::test]
#[ignore = "ADR 0022 gate; run explicitly"]
async fn gate5_write_benchmark() {
    for (label, pragma) in [
        ("default sync", None),
        ("synchronous=NORMAL", Some("NORMAL")),
        ("synchronous=OFF", Some("OFF")),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (_db, conn) = open(&dir.path().join("bench.db")).await;
        let _ = conn.pragma_update("journal_mode", "WAL").await;
        let _ = conn.pragma_update("foreign_keys", "ON").await;
        if let Some(p) = pragma {
            if let Err(e) = conn.pragma_update("synchronous", p).await {
                report(
                    "5.bench",
                    "FAIL",
                    format!("[{label}] PRAGMA synchronous: {e}"),
                );
                continue;
            }
        }
        let (_, fails) = apply_schema(&conn, false).await;
        let xml = "<message xmlns='jabber:client' from='a@x/r' to='b@x' type='chat' id='m'><body>"
            .to_owned()
            + &"hello ".repeat(60)
            + "</body></message>";
        let n_tx = 500usize;
        let t = Instant::now();
        let mut lat = Vec::with_capacity(n_tx);
        let mut seq = 0i64;
        for tx in 0..n_tx {
            let t1 = Instant::now();
            conn.execute("BEGIN IMMEDIATE", ()).await.unwrap();
            for s in 0..20 {
                seq += 1;
                conn.execute(
                    "INSERT INTO mam_messages(id,room_jid,timestamp,from_jid,to_jid,body,stanza_id,message_type,stanza_xml,archive_seq) VALUES (?1,?2,?3,'a@x/r','b@x',?4,?5,'chat',?6,?7)",
                    (format!("m-{tx}-{s}"), format!("room{}@x", s % 4), "2026-01-01T00:00:00Z", "hello", format!("sid-{seq}"), xml.clone(), seq),
                )
                .await
                .unwrap_or_else(|e| panic!("insert: {e}"));
            }
            conn.execute("COMMIT", ()).await.unwrap();
            lat.push(t1.elapsed());
        }
        let el = t.elapsed();
        lat.sort();
        report(
            "5.bench",
            "INFO",
            format!(
                "[{label}] {n_tx} tx x 20 stmts in {el:?}: {:.0} commits/s, {:.0} stmts/s, p50 {:?} p99 {:?} max {:?} (schema failures: {})",
                n_tx as f64 / el.as_secs_f64(),
                (n_tx * 20) as f64 / el.as_secs_f64(),
                lat[lat.len() / 2],
                lat[lat.len() * 99 / 100],
                lat[lat.len() - 1],
                fails.len()
            ),
        );
    }
}

// ---------------------------------------------------------------- (6) many tenants

fn rss_kb() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmRSS:"))
                .and_then(|l| l.split_whitespace().nth(1).and_then(|v| v.parse().ok()))
        })
        .unwrap_or(0)
}
fn fd_count() -> usize {
    std::fs::read_dir("/proc/self/fd")
        .map(|d| d.count())
        .unwrap_or(0)
}

#[tokio::test]
#[ignore = "ADR 0022 gate; run explicitly"]
async fn gate6_many_tenants() {
    const N: usize = 500;
    let dir = tempfile::tempdir().unwrap();
    let (rss0, fd0) = (rss_kb(), fd_count());
    report("6.baseline", "INFO", format!("rss={rss0}KB fds={fd0}"));

    // Phase A: create + apply full schema + checkpoint + close, sequentially.
    let mut times = Vec::new();
    let mut failing = 0;
    for i in 0..N {
        let t = Instant::now();
        let (db, conn) = open(&dir.path().join(format!("t{i}.db"))).await;
        let _ = conn.pragma_update("journal_mode", "WAL").await;
        let _ = conn.pragma_update("foreign_keys", "ON").await;
        let (_, f) = apply_schema(&conn, false).await;
        failing = f.len();
        let _ = conn.pragma_update("wal_checkpoint", "TRUNCATE").await;
        let _ = conn.cacheflush();
        drop(conn);
        drop(db);
        times.push(t.elapsed());
    }
    let (rss1, fd1) = (rss_kb(), fd_count());
    let sum: Duration = times.iter().sum();
    let mut sorted = times.clone();
    sorted.sort();
    let size = std::fs::metadata(dir.path().join("t0.db"))
        .map(|m| m.len())
        .unwrap_or(0);
    report(
        "6.create_schema_per_tenant",
        "INFO",
        format!(
            "{N} files: total {sum:?}, mean {:?}, p50 {:?}, p99 {:?}, first {:?}; db size {size}B; schema failures/tenant={failing}",
            sum / N as u32,
            sorted[N / 2],
            sorted[N * 99 / 100],
            times[0]
        ),
    );
    report(
        "6.after_create_close",
        "INFO",
        format!(
            "rss={rss1}KB (+{}KB) fds={fd1} (+{})",
            rss1 as i64 - rss0 as i64,
            fd1 as i64 - fd0 as i64
        ),
    );

    // Phase B: reopen all and hold open.
    let mut held: Vec<(Database, Connection)> = Vec::with_capacity(N);
    let t = Instant::now();
    let mut open_times = Vec::new();
    for i in 0..N {
        let t1 = Instant::now();
        let (db, conn) = open(&dir.path().join(format!("t{i}.db"))).await;
        let _ = conn.pragma_update("journal_mode", "WAL").await;
        let _ = conn.pragma_update("foreign_keys", "ON").await;
        let n = scalar_i64(&conn, "SELECT count(*) FROM sqlite_schema")
            .await
            .unwrap_or(-1);
        assert!(n > 0, "tenant {i} schema missing");
        open_times.push(t1.elapsed());
        held.push((db, conn));
    }
    let (rss2, fd2) = (rss_kb(), fd_count());
    open_times.sort();
    report(
        "6.reopen_500_held_open",
        "INFO",
        format!(
            "total {:?}, p50 {:?}, p99 {:?}",
            t.elapsed(),
            open_times[N / 2],
            open_times[N * 99 / 100]
        ),
    );
    report(
        "6.held_open_cost",
        "INFO",
        format!(
            "rss={rss2}KB (+{}KB over baseline, {}KB/tenant) fds={fd2} (+{}, {:.1}/tenant)",
            rss2 as i64 - rss0 as i64,
            (rss2 as i64 - rss1 as i64) / N as i64,
            fd2 as i64 - fd0 as i64,
            (fd2 as f64 - fd0 as f64) / N as f64
        ),
    );

    // One write on each held tenant, to see per-tenant WAL/fd growth.
    for (i, (_, c)) in held.iter().enumerate() {
        let _ = c.execute("INSERT INTO mam_messages(id,room_jid,timestamp,from_jid,to_jid,message_type,archive_seq) VALUES ('x','r','t','a','b','normal',1)", ()).await;
        let _ = i;
    }
    let (rss3, fd3) = (rss_kb(), fd_count());
    report(
        "6.after_one_write_each",
        "INFO",
        format!(
            "rss={rss3}KB fds={fd3} ({:.1}/tenant)",
            (fd3 as f64 - fd0 as f64) / N as f64
        ),
    );
    drop(held);
    let (rss4, fd4) = (rss_kb(), fd_count());
    report(
        "6.after_drop_all",
        "INFO",
        format!("rss={rss4}KB fds={fd4}"),
    );
}

#[test]
fn splitter_handles_triggers() {
    let s = split_statements(
        "CREATE TABLE a(x); CREATE TRIGGER t BEFORE UPDATE ON a BEGIN SELECT 1; SELECT 2; END; -- c;\nSELECT 'a;b';",
    );
    assert_eq!(s.len(), 3, "{s:?}");
}
