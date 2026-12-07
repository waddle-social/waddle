//! The one-off move of rows the deployment's database holds for a tenant
//! with its own database (ADR-0022): archive, inbox and offline rows move to
//! the owning tenant's database once, keep their XEP-0359 stanza ids and
//! XEP-0313 archive order, and survive an interrupted run.
#![cfg(feature = "test-support")]

use std::time::Duration;

use jid::BareJid;
use waddle_broker_core::identity::TenantId;
use waddle_server::db::{Database, DatabaseMamStorage, Value};
use waddle_server::server::tenant_row_move::{move_stranded_rows, RowMoveReport, RowMoveTarget};
use waddle_tenancy::{tenant_params, TenantDb, TenantDbOptions};
use waddle_ws_test_support::{TestServer, WsXmppClient};
use waddle_xmpp::mam::{MamArchiveKind, MamQuery, MamStorage};

const DEFAULT: &str = "default.example";
const OWNED: &str = "b.example";
const NO_DATABASE: &str = "c.example";

fn tenant(id: &str) -> TenantId {
    TenantId::parse(id).expect("tenant id")
}

fn tenant_of(address: &BareJid) -> Option<TenantId> {
    match address.domain().as_str() {
        DEFAULT | "muc.default.example" => Some(tenant(DEFAULT)),
        OWNED | "muc.b.example" => Some(tenant(OWNED)),
        NO_DATABASE => Some(tenant(NO_DATABASE)),
        _ => None,
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    deployment: Database,
    owned: Database,
}

impl Fixture {
    async fn new() -> Self {
        let dir = tempfile::tempdir().expect("data dir");
        let deployment = Database::open_local("deployment", dir.path().join("default.db"))
            .await
            .expect("deployment database");
        let owned = Database::open_local("owned", dir.path().join("b.db"))
            .await
            .expect("tenant database");
        Self {
            _dir: dir,
            deployment,
            owned,
        }
    }

    async fn run(&self) -> RowMoveReport {
        move_stranded_rows(
            &self.deployment,
            &tenant(DEFAULT),
            &[RowMoveTarget {
                tenant_id: tenant(OWNED),
                db: self.owned.clone(),
            }],
            &tenant_of,
        )
        .await
    }
}

async fn exec(db: &Database, sql: &str, params: Vec<Value>) {
    db.guard()
        .await
        .expect("connection")
        .execute(sql, params)
        .await
        .expect(sql);
}

fn text(value: &str) -> Value {
    Value::Text(value.to_owned())
}

/// Archive `id` in `archive` at `seq`, as the archive writer leaves it.
async fn archive(db: &Database, archive: &str, id: &str, seq: i64) {
    exec(
        db,
        "INSERT INTO mam_messages (id, room_jid, timestamp, from_jid, to_jid, body, stanza_id, archive_seq) VALUES (?, ?, '2026-12-01T10:00:00Z', 'peer@b.example', ?, ?, ?, ?)",
        vec![text(id), text(archive), text(archive), text(id), text(id), Value::Integer(seq)],
    )
    .await;
    exec(
        db,
        "INSERT INTO mam_archive_sequences (archive_jid, next_seq) VALUES (?, ?) ON CONFLICT (archive_jid) DO UPDATE SET next_seq = MAX(next_seq, excluded.next_seq)",
        vec![text(archive), Value::Integer(seq)],
    )
    .await;
}

async fn inbox(db: &Database, user: &str, partner: &str, stanza: &str) {
    exec(
        db,
        "INSERT INTO inbox_entries (user_jid, partner_jid, thread_id, kind, last_stanza_id, last_updated, unread) VALUES (?, ?, '', 'chat', ?, 1, 1)",
        vec![text(user), text(partner), text(stanza)],
    )
    .await;
}

async fn pending(db: &Database, row_id: &str, recipient: &str, stanza: &str) {
    exec(
        db,
        "INSERT INTO pending_delivery (row_id, recipient_jid, original_receipt_at, payload_kind, archive_stanza_by, archive_stanza_id, flushed_in_session, claim_token, claimed_at_ms, claim_offered) VALUES (?, ?, 1, 'archived', ?, ?, 'old-stream', 'old-claim', 5, 1)",
        vec![text(row_id), text(recipient), text(recipient), text(stanza)],
    )
    .await;
}

async fn strings(db: &Database, sql: &str, params: Vec<Value>) -> Vec<String> {
    let mut rows = db
        .guard()
        .await
        .expect("connection")
        .query(sql, params)
        .await
        .expect(sql);
    let mut out = Vec::new();
    while let Some(row) = rows.next().await.expect("row") {
        out.push(match row.value(0).expect("column") {
            Value::Text(value) => value,
            Value::Integer(value) => value.to_string(),
            other => format!("{other:?}"),
        });
    }
    out
}

async fn ids_of(db: &Database, table: &str, owner_column: &str, owner: &str) -> Vec<String> {
    let key = if table == "mam_messages" {
        "id"
    } else {
        "row_id"
    };
    strings(
        db,
        &format!("SELECT {key} FROM {table} WHERE {owner_column} = ? ORDER BY {key}"),
        vec![text(owner)],
    )
    .await
}

/// The ids of `archive` in XEP-0313 archive order, through the archive
/// store the tenant serves queries with.
async fn archive_order(db: &Database, archive: &str) -> Vec<String> {
    let jid = BareJid::new(archive).expect("archive jid");
    DatabaseMamStorage::new(db.clone())
        .query_messages(
            &jid,
            MamArchiveKind::Personal,
            &MamQuery {
                max: Some(500),
                ..MamQuery::default()
            },
        )
        .await
        .expect("archive query")
        .messages
        .into_iter()
        .map(|message| message.id)
        .collect()
}

async fn seed_deployment(db: &Database) {
    // An archive the tenant never wrote, with a gap in its ordinals.
    archive(db, "fresh@b.example", "fresh-1", 5).await;
    archive(db, "fresh@b.example", "fresh-2", 7).await;
    // An archive the tenant has written since the fix.
    archive(db, "dm@b.example", "old-1", 1).await;
    archive(db, "dm@b.example", "old-2", 2).await;
    // A room archive of the tenant.
    archive(db, "lobby@muc.b.example", "room-1", 1).await;
    inbox(db, "dm@b.example", "peer@b.example", "old-2").await;
    pending(db, "p-old-2", "dm@b.example", "old-2").await;
    // The default tenant's rows, an unserved domain's and a tenant's whose
    // database is not open.
    archive(db, "alice@default.example", "default-1", 1).await;
    inbox(db, "alice@default.example", "dm@b.example", "default-1").await;
    pending(db, "p-default", "alice@default.example", "default-1").await;
    archive(db, "ghost@unserved.example", "ghost-1", 1).await;
    pending(db, "p-ghost", "ghost@unserved.example", "ghost-1").await;
    archive(db, "carol@c.example", "carol-1", 1).await;
}

#[tokio::test]
async fn stranded_rows_move_to_their_tenant_once_and_keep_archive_order() {
    let fixture = Fixture::new().await;
    seed_deployment(&fixture.deployment).await;
    // Written on the tenant's own database since the fix.
    archive(&fixture.owned, "dm@b.example", "post-1", 1).await;

    let report = fixture.run().await;
    assert_eq!(
        report,
        RowMoveReport {
            moved: 7,
            already_present: 0,
            left_in_place: 3,
            failed_owners: 0,
        }
    );

    // The tenant's archives hold the moved rows under their original ids.
    // An archive it never wrote keeps its ordinals; in one it has written,
    // the moved rows follow its own in the deployment's order.
    assert_eq!(
        archive_order(&fixture.owned, "fresh@b.example").await,
        ["fresh-1", "fresh-2"]
    );
    assert_eq!(
        strings(
            &fixture.owned,
            "SELECT archive_seq FROM mam_messages WHERE room_jid = 'fresh@b.example' ORDER BY archive_seq",
            vec![],
        )
        .await,
        ["5", "7"]
    );
    assert_eq!(
        archive_order(&fixture.owned, "dm@b.example").await,
        ["post-1", "old-1", "old-2"]
    );
    assert_eq!(
        archive_order(&fixture.owned, "lobby@muc.b.example").await,
        ["room-1"]
    );
    // The next archived message is ordered after the moved ones.
    assert_eq!(
        strings(
            &fixture.owned,
            "SELECT next_seq FROM mam_archive_sequences WHERE archive_jid = 'dm@b.example'",
            vec![],
        )
        .await,
        ["3"]
    );
    assert_eq!(
        strings(
            &fixture.owned,
            "SELECT last_stanza_id FROM inbox_entries WHERE user_jid = 'dm@b.example'",
            vec![],
        )
        .await,
        ["old-2"]
    );
    // The offline row is offered afresh on the tenant and gets a recovery
    // ordinal there.
    assert_eq!(
        strings(
            &fixture.owned,
            "SELECT COALESCE(flushed_in_session, 'none') || ':' || COALESCE(claim_token, 'none') || ':' || claim_offered || ':' || (notification_recovery_ordinal IS NOT NULL) FROM pending_delivery WHERE row_id = 'p-old-2'",
            vec![],
        )
        .await,
        ["none:none:0:1"]
    );

    // Gone from the deployment's database; everything else stays.
    for (table, column, owner) in [
        ("mam_messages", "room_jid", "fresh@b.example"),
        ("mam_messages", "room_jid", "dm@b.example"),
        ("mam_messages", "room_jid", "lobby@muc.b.example"),
        ("pending_delivery", "recipient_jid", "dm@b.example"),
    ] {
        assert!(ids_of(&fixture.deployment, table, column, owner)
            .await
            .is_empty());
    }
    assert!(strings(
        &fixture.deployment,
        "SELECT user_jid FROM inbox_entries WHERE user_jid = 'dm@b.example'",
        vec![]
    )
    .await
    .is_empty());
    for (table, column, owner, ids) in [
        (
            "mam_messages",
            "room_jid",
            "alice@default.example",
            vec!["default-1"],
        ),
        (
            "mam_messages",
            "room_jid",
            "ghost@unserved.example",
            vec!["ghost-1"],
        ),
        (
            "mam_messages",
            "room_jid",
            "carol@c.example",
            vec!["carol-1"],
        ),
        (
            "pending_delivery",
            "recipient_jid",
            "alice@default.example",
            vec!["p-default"],
        ),
        (
            "pending_delivery",
            "recipient_jid",
            "ghost@unserved.example",
            vec!["p-ghost"],
        ),
    ] {
        assert_eq!(ids_of(&fixture.deployment, table, column, owner).await, ids);
        assert!(ids_of(&fixture.owned, table, column, owner)
            .await
            .is_empty());
    }
    assert_eq!(
        strings(
            &fixture.deployment,
            "SELECT partner_jid FROM inbox_entries WHERE user_jid = 'alice@default.example'",
            vec![]
        )
        .await,
        ["dm@b.example"]
    );

    // A second start moves nothing.
    let again = fixture.run().await;
    assert_eq!(
        again,
        RowMoveReport {
            left_in_place: 3,
            ..RowMoveReport::default()
        }
    );
    assert_eq!(
        archive_order(&fixture.owned, "dm@b.example").await,
        ["post-1", "old-1", "old-2"]
    );
}

#[tokio::test]
async fn a_run_interrupted_after_the_copy_recovers_without_duplicates() {
    let fixture = Fixture::new().await;
    archive(&fixture.deployment, "dm@b.example", "old-1", 1).await;
    archive(&fixture.deployment, "dm@b.example", "old-2", 2).await;
    archive(&fixture.deployment, "dm@b.example", "old-3", 3).await;
    pending(&fixture.deployment, "p-old-1", "dm@b.example", "old-1").await;
    // The interrupted run committed the copy of the first rows on the
    // tenant and stopped before deleting them from the deployment's.
    archive(&fixture.owned, "dm@b.example", "old-1", 1).await;
    archive(&fixture.owned, "dm@b.example", "old-2", 2).await;
    exec(
        &fixture.owned,
        "INSERT INTO pending_delivery (row_id, recipient_jid, original_receipt_at, payload_kind, archive_stanza_by, archive_stanza_id) VALUES ('p-old-1', 'dm@b.example', 1, 'archived', 'dm@b.example', 'old-1')",
        vec![],
    )
    .await;

    let report = fixture.run().await;
    assert_eq!(report.moved, 1);
    assert_eq!(report.already_present, 3);
    assert_eq!(
        archive_order(&fixture.owned, "dm@b.example").await,
        ["old-1", "old-2", "old-3"]
    );
    assert_eq!(
        ids_of(
            &fixture.owned,
            "pending_delivery",
            "recipient_jid",
            "dm@b.example"
        )
        .await,
        ["p-old-1"]
    );
    assert!(ids_of(
        &fixture.deployment,
        "mam_messages",
        "room_jid",
        "dm@b.example"
    )
    .await
    .is_empty());
    assert!(ids_of(
        &fixture.deployment,
        "pending_delivery",
        "recipient_jid",
        "dm@b.example"
    )
    .await
    .is_empty());
}

#[tokio::test]
async fn an_archive_larger_than_a_batch_moves_in_order() {
    let fixture = Fixture::new().await;
    for seq in 1..=450 {
        archive(
            &fixture.deployment,
            "busy@b.example",
            &format!("m-{seq:04}"),
            seq,
        )
        .await;
    }
    archive(&fixture.owned, "busy@b.example", "post-1", 1).await;

    let report = fixture.run().await;
    assert_eq!(report.moved, 450);
    let expected: Vec<String> = std::iter::once("post-1".to_owned())
        .chain((1..=450).map(|seq| format!("m-{seq:04}")))
        .collect();
    assert_eq!(
        archive_order(&fixture.owned, "busy@b.example").await,
        expected
    );
    assert_eq!(
        strings(
            &fixture.owned,
            "SELECT COUNT(*) || ':' || MIN(archive_seq) || ':' || MAX(archive_seq) FROM mam_messages WHERE room_jid = 'busy@b.example' AND id <> 'post-1'",
            vec![],
        )
        .await,
        ["450:2:451"]
    );
}

async fn query_file(path: &std::path::Path, sql: &str) -> Vec<String> {
    let db = TenantDb::open(path, TenantDbOptions::default())
        .await
        .expect("open tenant database");
    let rows = db.query(sql, tenant_params![]).await.expect(sql);
    let out = rows
        .iter()
        .map(|row| row.text(0).expect("text").to_owned())
        .collect();
    db.close().await.expect("close");
    out
}

async fn execute_file(path: &std::path::Path, sql: &str) {
    let db = TenantDb::open(path, TenantDbOptions::default())
        .await
        .expect("open tenant database");
    db.execute(sql, tenant_params![]).await.expect(sql);
    db.close().await.expect("close");
}

fn start(data_dir: &str, tenants_dir: &str) -> TestServer {
    TestServer::start_with_extra_envs(
        &[],
        &[
            ("WADDLE_TURSO_DATA_DIR", data_dir),
            ("WADDLE_TENANTS_DIR", tenants_dir),
        ],
    )
}

#[tokio::test]
async fn the_server_moves_stranded_rows_at_startup() {
    let data = tempfile::tempdir().expect("data dir");
    let tenants = tempfile::tempdir().expect("tenants dir");
    crate::tenant_storage_startup::write_manifests(tenants.path());
    let data_dir = data.path().to_string_lossy().into_owned();
    let tenants_dir = tenants.path().to_string_lossy().into_owned();
    // A first start provisions and attests both databases.
    let server = start(&data_dir, &tenants_dir);
    let mut client = WsXmppClient::connect_and_auth(
        &server.ws_url(),
        "localhost",
        "admin",
        server.fixed_account_password(),
        "desk",
    )
    .await
    .expect("sign in");
    drop(client.recv_timeout(Duration::from_millis(200)).await);
    drop(client);
    drop(server);

    let deployment = data.path().join("localhost.db");
    let second = data.path().join("second.test.db");
    execute_file(
        &deployment,
        "INSERT INTO mam_messages (id, room_jid, timestamp, from_jid, to_jid, body, archive_seq) VALUES ('stranded-1', 'bob@second.test', '2026-12-01T10:00:00Z', 'eve@second.test', 'bob@second.test', 'hi', 1)",
    )
    .await;

    drop(start(&data_dir, &tenants_dir));
    assert_eq!(
        query_file(
            &second,
            "SELECT id FROM mam_messages WHERE room_jid = 'bob@second.test'"
        )
        .await,
        ["stranded-1"]
    );
    assert!(query_file(
        &deployment,
        "SELECT id FROM mam_messages WHERE room_jid = 'bob@second.test'"
    )
    .await
    .is_empty());
}
