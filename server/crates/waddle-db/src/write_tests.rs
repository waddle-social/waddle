//! [`Database::write`]: one synchronous write transaction on the owner
//! thread, committed on `Ok`, rolled back on `Err` or panic, and measured as a
//! write transaction against the call site.

use std::time::Duration;

use waddle_xmpp::telemetry::db_writer::install_db_writer_observer;
use waddle_xmpp::telemetry::test_support::{self, MetricsTestGuard};

use super::{Database, DatabaseError, TxSite, Value};

#[derive(Debug, PartialEq)]
enum Refused {
    Domain,
    Database(String),
}

impl From<DatabaseError> for Refused {
    fn from(error: DatabaseError) -> Self {
        Self::Database(error.to_string())
    }
}

async fn database(name: &str) -> (tempfile::TempDir, Database) {
    let directory = tempfile::tempdir().expect("directory");
    let db = Database::open_local(name, directory.path().join("w.db"))
        .await
        .expect("database");
    db.write(|tx| {
        tx.execute_batch("CREATE TABLE w (id INTEGER PRIMARY KEY, name TEXT, note TEXT)")
    })
    .await
    .map_err(|error: DatabaseError| error)
    .expect("create table");
    (directory, db)
}

async fn count(db: &Database) -> i64 {
    let conn = db.guard().await.expect("guard");
    let mut rows = conn
        .query("SELECT COUNT(*) FROM w", ())
        .await
        .expect("count");
    rows.next()
        .await
        .expect("next")
        .expect("row")
        .get::<i64>(0)
        .expect("decode")
}

#[tokio::test]
async fn write_commits_and_returns_the_closure_value() {
    let (_directory, db) = database("write-commit").await;
    let changed: u64 = db
        .write(|tx| {
            tx.execute("INSERT INTO w (id, name) VALUES (?, ?)", db_params![1, "a"])?;
            tx.execute("INSERT INTO w (id, name) VALUES (?, ?)", db_params![2, "b"])?;
            // The closure reads its own uncommitted writes.
            let seen = tx
                .query_one("SELECT COUNT(*) FROM w", ())?
                .expect("count row");
            assert_eq!(seen.get::<i64>(0)?, 2);
            tx.execute("UPDATE w SET name = 'z'", ())
        })
        .await
        .expect("write");
    assert_eq!(changed, 2);
    assert_eq!(count(&db).await, 2);
}

#[tokio::test]
async fn write_rolls_back_when_the_closure_returns_err() {
    let (_directory, db) = database("write-err").await;
    let result: Result<(), Refused> = db
        .write(|tx| {
            tx.execute("INSERT INTO w (id, name) VALUES (1, 'a')", ())?;
            Err(Refused::Domain)
        })
        .await;
    assert_eq!(result, Err(Refused::Domain));
    assert_eq!(count(&db).await, 0, "the insert rolled back");

    // The writer is free again.
    let ok: Result<(), Refused> = db
        .write(|tx| {
            tx.execute("INSERT INTO w (id, name) VALUES (1, 'a')", ())
                .map(|_| ())
                .map_err(Refused::from)
        })
        .await;
    assert_eq!(ok, Ok(()));
    assert_eq!(count(&db).await, 1);
}

#[tokio::test]
async fn write_rolls_back_on_a_statement_error_and_classifies_it() {
    let (_directory, db) = database("write-sql-err").await;
    let result: Result<(), DatabaseError> = db
        .write(|tx| {
            tx.execute("INSERT INTO w (id, name) VALUES (1, 'a')", ())?;
            tx.execute("INSERT INTO w (id, name) VALUES (1, 'dup')", ())?;
            Ok(())
        })
        .await;
    let error = result.expect_err("duplicate key");
    assert_eq!(error.kind(), crate::DatabaseErrorKind::Constraint);
    assert_eq!(count(&db).await, 0);
}

#[tokio::test]
async fn write_rolls_back_on_panic_and_keeps_the_database_usable() {
    let (_directory, db) = database("write-panic").await;
    let result: Result<(), Refused> = db
        .write(|tx| {
            tx.execute("INSERT INTO w (id, name) VALUES (1, 'a')", ())?;
            panic!("boom");
        })
        .await;
    match result {
        Err(Refused::Database(message)) => assert!(message.contains("boom"), "{message}"),
        other => panic!("expected the panic as a database error, got {other:?}"),
    }
    assert_eq!(count(&db).await, 0, "the insert rolled back");

    let changed: u64 = db
        .write(|tx| tx.execute("INSERT INTO w (id, name) VALUES (2, 'b')", ()))
        .await
        .map_err(|error: DatabaseError| error)
        .expect("write after panic");
    assert_eq!(changed, 1);
    assert_eq!(count(&db).await, 1);
}

#[tokio::test]
async fn write_binds_params_and_decodes_rows() {
    let (_directory, db) = database("write-rows").await;
    let rows: Vec<(i64, String, Option<String>)> = db
        .write(|tx| {
            let note: Option<String> = None;
            tx.execute(
                "INSERT INTO w (id, name, note) VALUES (?, ?, ?)",
                db_params![1_i64, "one", note],
            )?;
            tx.execute(
                "INSERT INTO w (id, name, note) VALUES (?, ?, ?)",
                vec![
                    Value::Integer(2),
                    Value::Text("two".into()),
                    Value::from("n"),
                ],
            )?;
            tx.execute(
                "INSERT INTO w (id, name) VALUES (?, ?)",
                [Value::Integer(3), Value::Text("three".into())],
            )?;
            tx.execute("INSERT INTO w (id, name) VALUES (?, ?)", (4, "four"))?;
            let mut rows = tx.query("SELECT id, name, note FROM w ORDER BY id", ())?;
            assert_eq!(rows.column_count(), 3);
            let mut out = Vec::new();
            while let Some(row) = rows.next_row() {
                out.push((row.get(0)?, row.get(1)?, row.get(2)?));
            }
            assert!(tx
                .query_one("SELECT id FROM w WHERE id = ?", db_params![99])?
                .is_none());
            let one = tx
                .query_one("SELECT name FROM w WHERE id = ?", db_params![1])?
                .expect("row 1");
            assert_eq!(one.get::<String>(0)?, "one");
            Ok::<_, DatabaseError>(out)
        })
        .await
        .expect("write");
    assert_eq!(
        rows,
        vec![
            (1, "one".to_owned(), None),
            (2, "two".to_owned(), Some("n".to_owned())),
            (3, "three".to_owned(), None),
            (4, "four".to_owned(), None),
        ]
    );
}

/// The label of the line this is called on.
#[track_caller]
fn here() -> &'static str {
    TxSite::caller().label()
}

async fn hold_count(guard: &MetricsTestGuard, site: &str, outcome: &str) -> u64 {
    for _ in 0..200 {
        let found = guard.histogram_count(
            "waddle.db.writer.hold",
            &[("site", site), ("outcome", outcome)],
        );
        if let Some(count) = found.filter(|count| *count > 0) {
            return count;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    0
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn write_is_measured_as_a_write_transaction_at_the_callers_site() {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let (_directory, db) = database("write-metrics").await;

    // `here()` and `write` share a line, so the label is the write call's.
    let commit_work = |tx: &mut crate::WriteTransaction<'_, '_>| {
        tx.execute("INSERT INTO w (id, name) VALUES (1, 'a')", ())?;
        // Hold the writer thread (not the async runtime) so the hold time is visible.
        let held = std::time::Instant::now();
        while held.elapsed() < Duration::from_millis(60) {
            std::hint::spin_loop();
        }
        tx.query("SELECT id FROM w", ())?;
        Ok::<_, DatabaseError>(())
    };
    let refuse = |_: &mut crate::WriteTransaction<'_, '_>| Err::<(), _>(Refused::Domain);
    let panic_work =
        |_: &mut crate::WriteTransaction<'_, '_>| -> Result<(), DatabaseError> { panic!("boom") };
    let (committed_site, committed) = (here(), db.write(commit_work).await);
    committed.expect("commit");
    let (refused_site, refused) = (here(), db.write(refuse).await);
    assert_eq!(refused, Err(Refused::Domain));
    let (panicked_site, panicked) = (here(), db.write(panic_work).await);
    assert!(panicked.is_err());

    assert!(
        committed_site.starts_with("db/write_tests.rs:"),
        "crate-relative label of the real caller: {committed_site}"
    );
    assert_eq!(hold_count(&guard, committed_site, "commit").await, 1);
    assert_eq!(hold_count(&guard, refused_site, "rollback").await, 1);
    assert_eq!(hold_count(&guard, panicked_site, "rollback").await, 1);
    let hold = guard
        .histogram_sum(
            "waddle.db.writer.hold",
            &[("site", committed_site), ("outcome", "commit")],
        )
        .expect("hold sum");
    assert!(hold >= 0.05, "hold covers the closure's run: {hold}");
    assert_eq!(
        guard.histogram_sum("waddle.db.tx.statements", &[("site", committed_site)]),
        Some(2.0)
    );
    assert!(
        guard
            .histogram_count("waddle.db.job.run", &[("site", committed_site)])
            .is_none(),
        "a closure transaction is not an autocommit job"
    );
}

mod commands {
    use kameo::actor::Spawn;

    use crate::actor::{ClaimMucInvite, ClaimMucInviteError, DbActor, DbExecuteAtomic};
    use crate::{Database, DatabaseError};

    async fn spawn(name: &str) -> (tempfile::TempDir, Database, kameo::actor::ActorRef<DbActor>) {
        let directory = tempfile::tempdir().expect("directory");
        let db = Database::open_local(name, directory.path().join("c.db"))
            .await
            .expect("database");
        let actor = DbActor::spawn(DbActor::new(db.clone()));
        (directory, db, actor)
    }

    #[tokio::test]
    async fn execute_atomic_commits_every_statement_or_none() {
        let (_directory, db, actor) = spawn("atomic").await;
        db.execute("CREATE TABLE a (id INTEGER PRIMARY KEY)")
            .await
            .expect("table");
        let changed = actor
            .ask(DbExecuteAtomic {
                statements: vec![
                    ("INSERT INTO a (id) VALUES (?)".into(), db_params![1]),
                    ("INSERT INTO a (id) VALUES (?)".into(), db_params![2]),
                    ("DELETE FROM a WHERE id = ?".into(), db_params![1]),
                ],
            })
            .await
            .expect("atomic");
        assert_eq!(changed, vec![1, 1, 1]);

        let failed = actor
            .ask(DbExecuteAtomic {
                statements: vec![
                    ("INSERT INTO a (id) VALUES (?)".into(), db_params![3]),
                    ("INSERT INTO a (id) VALUES (?)".into(), db_params![2]),
                ],
            })
            .await;
        assert!(failed.is_err(), "the duplicate key fails the whole batch");
        let mut rows = db
            .guard()
            .await
            .expect("guard")
            .query("SELECT id FROM a ORDER BY id", ())
            .await
            .expect("rows");
        let mut ids = Vec::new();
        while let Some(row) = rows.next_row() {
            ids.push(row.get::<i64>(0).expect("id"));
        }
        assert_eq!(ids, vec![2], "id 3 rolled back with the failed batch");
    }

    #[tokio::test]
    async fn claim_muc_invite_claims_once_and_replays_its_own_outcome() {
        let (_directory, db, actor) = spawn("claim").await;
        let key = waddle_xmpp::ingress::MessageKey::new();
        let claim = |key, not_after| ClaimMucInvite {
            message_key: key,
            room: "room@muc.example.com".parse().expect("room"),
            invitee: "bob@example.com".parse().expect("invitee"),
            inviter: "alice@example.com".parse().expect("inviter"),
            created_after: chrono::Utc::now() - chrono::Duration::days(30),
            not_after,
        };

        let missing = actor.ask(claim(key, None)).await;
        assert!(matches!(
            missing,
            Err(kameo::error::SendError::HandlerError(
                ClaimMucInviteError::CanonicalMissing
            ))
        ));

        let write = |sql: &'static str, params: Vec<crate::Value>| {
            let db = db.clone();
            async move {
                db.write(move |tx| tx.execute(sql, params))
                    .await
                    .map_err(|error: DatabaseError| error)
                    .expect("seed")
            }
        };
        write(
            "INSERT INTO ingress_messages (message_key, digest_version, digest) VALUES (?, 1, zeroblob(32))",
            db_params![key.to_storage().to_string()],
        )
        .await;
        write(
            "INSERT INTO muc_pending_invites (room_jid, invitee_jid, inviter_jid, created_at) VALUES (?, ?, ?, ?)",
            db_params![
                "room@muc.example.com",
                "bob@example.com",
                "alice@example.com",
                chrono::Utc::now().to_rfc3339()
            ],
        )
        .await;

        assert!(actor.ask(claim(key, None)).await.expect("first claim"));
        // The retry finds its own journal entry; the pending row is gone.
        assert!(actor.ask(claim(key, None)).await.expect("replay"));
        // Another message finds nothing left to claim.
        let other = waddle_xmpp::ingress::MessageKey::new();
        write(
            "INSERT INTO ingress_messages (message_key, digest_version, digest) VALUES (?, 1, zeroblob(32))",
            db_params![other.to_storage().to_string()],
        )
        .await;
        assert!(!actor.ask(claim(other, None)).await.expect("second message"));
    }
}
