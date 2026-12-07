//! The one-off move of rows the deployment's database holds for a tenant
//! with its own database (ADR-0022): archive, inbox and offline rows move to
//! the owning tenant's database once, keep their XEP-0359 stanza ids and
//! XEP-0313 archive order, and survive an interrupted run. A tenant is
//! served only once its rows have all moved, whether it is opened at
//! startup or by a running server, so its live writes never get ahead of
//! its stranded archive ("Order within the archive MUST be preserved").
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
    inbox_at(db, user, partner, stanza, 1, 1, None).await;
}

/// An inbox row last updated at `updated` with `unread` messages, read
/// through `read_ordinal`.
async fn inbox_at(
    db: &Database,
    user: &str,
    partner: &str,
    stanza: &str,
    updated: i64,
    unread: i64,
    read_ordinal: Option<i64>,
) {
    exec(
        db,
        "INSERT INTO inbox_entries (user_jid, partner_jid, thread_id, kind, last_stanza_id, last_updated, unread, preview, read_ordinal) VALUES (?, ?, '', 'chat', ?, ?, ?, ?, ?)",
        vec![
            text(user),
            text(partner),
            text(stanza),
            Value::Integer(updated),
            Value::Integer(unread),
            text(stanza),
            read_ordinal.map_or(Value::NullInteger, Value::Integer),
        ],
    )
    .await;
}

/// Make every archive write on `db` fail, as a database that rejects writes.
async fn refuse_archive_writes(db: &Database) {
    exec(db, REFUSE_ARCHIVE_WRITES, vec![]).await;
}

const REFUSE_ARCHIVE_WRITES: &str = "CREATE TRIGGER refuse_archive_writes BEFORE INSERT ON mam_messages BEGIN SELECT RAISE(ABORT, 'archive writes refused'); END";

/// [`REFUSE_ARCHIVE_WRITES`] until the unix time `until`, so a database
/// takes the rows later without being written to meanwhile.
fn refuse_archive_writes_until(until: u64) -> String {
    format!("CREATE TRIGGER refuse_archive_writes BEFORE INSERT ON mam_messages WHEN CAST(strftime('%s', 'now') AS INTEGER) < {until} BEGIN SELECT RAISE(ABORT, 'archive writes refused'); END")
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
            ..RowMoveReport::default()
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

#[tokio::test]
async fn a_failed_move_leaves_its_tenant_unmoved_and_its_rows_in_place() {
    let fixture = Fixture::new().await;
    archive(&fixture.deployment, "dm@b.example", "old-1", 1).await;
    inbox(
        &fixture.deployment,
        "dm@b.example",
        "peer@b.example",
        "old-1",
    )
    .await;
    pending(&fixture.deployment, "p-old-1", "dm@b.example", "old-1").await;
    refuse_archive_writes(&fixture.owned).await;

    let report = fixture.run().await;
    assert_eq!(report.failed_owners, 1);
    assert_eq!(
        report.unmoved.into_iter().collect::<Vec<_>>(),
        [tenant(OWNED)]
    );
    // The owner's archive did not move, and neither did the rows that
    // follow it.
    assert_eq!(
        ids_of(
            &fixture.deployment,
            "mam_messages",
            "room_jid",
            "dm@b.example"
        )
        .await,
        ["old-1"]
    );
    assert_eq!(
        ids_of(
            &fixture.deployment,
            "pending_delivery",
            "recipient_jid",
            "dm@b.example"
        )
        .await,
        ["p-old-1"]
    );
    assert!(ids_of(
        &fixture.owned,
        "pending_delivery",
        "recipient_jid",
        "dm@b.example"
    )
    .await
    .is_empty());
}

#[tokio::test]
async fn a_stranded_inbox_row_merges_into_the_tenants_row_for_the_conversation() {
    let fixture = Fixture::new().await;
    // The tenant's row is the newer for `peer`; the stranded row is the
    // newer for `friend`.
    inbox_at(
        &fixture.owned,
        "dm@b.example",
        "peer@b.example",
        "post-1",
        20,
        2,
        Some(7),
    )
    .await;
    inbox_at(
        &fixture.deployment,
        "dm@b.example",
        "peer@b.example",
        "old-1",
        10,
        3,
        Some(4),
    )
    .await;
    inbox_at(
        &fixture.owned,
        "dm@b.example",
        "friend@b.example",
        "post-2",
        10,
        1,
        None,
    )
    .await;
    inbox_at(
        &fixture.deployment,
        "dm@b.example",
        "friend@b.example",
        "old-2",
        30,
        4,
        Some(9),
    )
    .await;

    let report = fixture.run().await;
    assert_eq!(report.moved, 2);
    assert!(report.unmoved.is_empty());
    // The newer row's last message, unread counts added up, and the
    // tenant's own read position.
    let merged = "SELECT partner_jid || ':' || last_stanza_id || ':' || preview || ':' || last_updated || ':' || unread || ':' || COALESCE(read_ordinal, 'none') FROM inbox_entries WHERE user_jid = 'dm@b.example' ORDER BY partner_jid";
    let expected = [
        "friend@b.example:old-2:old-2:30:5:none",
        "peer@b.example:post-1:post-1:20:5:7",
    ];
    assert_eq!(strings(&fixture.owned, merged, vec![]).await, expected);
    assert!(strings(
        &fixture.deployment,
        "SELECT user_jid FROM inbox_entries",
        vec![]
    )
    .await
    .is_empty());

    // The records of the merged rows are dropped with them, and a second
    // start merges nothing.
    assert!(strings(&fixture.owned, MOVES, vec![]).await.is_empty());
    assert_eq!(fixture.run().await, RowMoveReport::default());
    assert_eq!(strings(&fixture.owned, merged, vec![]).await, expected);
}

/// The inbox rows a tenant records as taken from the deployment's database.
const MOVES: &str = "SELECT partner_jid FROM inbox_entry_moves ORDER BY partner_jid";

const UNREAD: &str = "SELECT partner_jid || ':' || last_stanza_id || ':' || unread || ':' || reply_count FROM inbox_entries WHERE user_jid = 'dm@b.example' ORDER BY partner_jid";

#[tokio::test]
async fn an_inbox_merge_interrupted_before_its_delete_counts_once() {
    let fixture = Fixture::new().await;
    // `peer` merges into the tenant's row; `friend` is new to the tenant.
    inbox_at(
        &fixture.owned,
        "dm@b.example",
        "peer@b.example",
        "post-1",
        20,
        2,
        Some(7),
    )
    .await;
    inbox_at(
        &fixture.deployment,
        "dm@b.example",
        "peer@b.example",
        "old-1",
        10,
        3,
        Some(4),
    )
    .await;
    inbox_at(
        &fixture.deployment,
        "dm@b.example",
        "friend@b.example",
        "old-2",
        30,
        4,
        None,
    )
    .await;
    // The run stops after the tenant's copy commits and before the
    // deployment's delete, as a crash between the two would.
    exec(
        &fixture.deployment,
        "CREATE TRIGGER refuse_inbox_deletes BEFORE DELETE ON inbox_entries BEGIN SELECT RAISE(ABORT, 'inbox deletes refused'); END",
        vec![],
    )
    .await;
    let interrupted = fixture.run().await;
    assert_eq!(
        interrupted.unmoved.into_iter().collect::<Vec<_>>(),
        [tenant(OWNED)]
    );
    let merged_once = ["friend@b.example:old-2:4:0", "peer@b.example:post-1:5:0"];
    assert_eq!(strings(&fixture.owned, UNREAD, vec![]).await, merged_once);
    assert_eq!(
        strings(&fixture.owned, MOVES, vec![]).await,
        ["friend@b.example", "peer@b.example"]
    );

    // The next start finds both rows taken: it only deletes them, and the
    // stranded unread messages are counted once.
    exec(
        &fixture.deployment,
        "DROP TRIGGER refuse_inbox_deletes",
        vec![],
    )
    .await;
    let recovered = fixture.run().await;
    assert_eq!(
        (
            recovered.moved,
            recovered.already_present,
            recovered.unmoved.len()
        ),
        (0, 2, 0)
    );
    assert_eq!(strings(&fixture.owned, UNREAD, vec![]).await, merged_once);
    assert!(strings(
        &fixture.deployment,
        "SELECT partner_jid FROM inbox_entries",
        vec![]
    )
    .await
    .is_empty());
    assert!(strings(&fixture.owned, MOVES, vec![]).await.is_empty());

    // A clean start after that is a no-op.
    assert_eq!(fixture.run().await, RowMoveReport::default());
    assert_eq!(strings(&fixture.owned, UNREAD, vec![]).await, merged_once);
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

const STRANDED: &str = "SELECT id FROM mam_messages WHERE room_jid = 'bob@second.test'";

/// The data and tenants directories of a server whose deployment database
/// holds a stranded archived message of `bob@second.test`, after a first
/// start provisioned and attested both tenants' databases.
struct Stranded {
    data: tempfile::TempDir,
    tenants: tempfile::TempDir,
}

impl Stranded {
    async fn new() -> Self {
        let data = tempfile::tempdir().expect("data dir");
        let tenants = tempfile::tempdir().expect("tenants dir");
        crate::tenant_storage_startup::write_manifests(tenants.path());
        let stranded = Self { data, tenants };
        let server = stranded.start();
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
        execute_file(
            &stranded.deployment(),
            "INSERT INTO mam_messages (id, room_jid, timestamp, from_jid, to_jid, body, archive_seq) VALUES ('stranded-1', 'bob@second.test', '2026-12-01T10:00:00Z', 'eve@second.test', 'bob@second.test', 'hi', 1)",
        )
        .await;
        stranded
    }

    fn start(&self) -> TestServer {
        let data_dir = self.data.path().to_string_lossy().into_owned();
        let tenants_dir = self.tenants.path().to_string_lossy().into_owned();
        TestServer::start_with_extra_envs(
            &[],
            &[
                ("WADDLE_TURSO_DATA_DIR", data_dir.as_str()),
                ("WADDLE_TENANTS_DIR", tenants_dir.as_str()),
            ],
        )
    }

    fn deployment(&self) -> std::path::PathBuf {
        self.data.path().join("localhost.db")
    }

    fn second(&self) -> std::path::PathBuf {
        self.data.path().join("second.test.db")
    }

    fn second_manifest(&self) -> std::path::PathBuf {
        self.tenants.path().join("second.test.json")
    }

    /// Take `second.test` out of the tenants directory, keeping its manifest.
    fn withhold_second(&self) -> Vec<u8> {
        let manifest = std::fs::read(self.second_manifest()).expect("read manifest");
        std::fs::remove_file(self.second_manifest()).expect("remove manifest");
        manifest
    }

    /// Where the stranded message is: on the deployment's database and on
    /// `second.test`'s.
    async fn stranded_on(&self) -> (Vec<String>, Vec<String>) {
        (
            query_file(&self.deployment(), STRANDED).await,
            query_file(&self.second(), STRANDED).await,
        )
    }
}

/// Whether `server` serves the tenant at `host`: a WebSocket upgrade for an
/// unknown host is refused.
async fn serves(server: &TestServer, host: &str) -> bool {
    WsXmppClient::connect_with_host(&server.ws_url(), host)
        .await
        .is_ok()
}

async fn serves_within(server: &TestServer, host: &str, budget: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + budget;
    while tokio::time::Instant::now() < deadline {
        if serves(server, host).await {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    false
}

fn moved() -> (Vec<String>, Vec<String>) {
    (Vec::new(), vec!["stranded-1".to_owned()])
}

fn left_in_place() -> (Vec<String>, Vec<String>) {
    (vec!["stranded-1".to_owned()], Vec::new())
}

#[tokio::test]
async fn the_server_moves_stranded_rows_at_startup() {
    let stranded = Stranded::new().await;
    let server = stranded.start();
    assert!(serves(&server, "second.test").await);
    drop(server);
    assert_eq!(stranded.stranded_on().await, moved());
}

#[tokio::test]
async fn a_tenant_whose_rows_did_not_move_is_not_served_at_startup() {
    let stranded = Stranded::new().await;
    execute_file(&stranded.second(), REFUSE_ARCHIVE_WRITES).await;

    let server = stranded.start();
    assert!(
        !serves(&server, "second.test").await,
        "a tenant whose stranded rows did not move is disabled"
    );
    assert!(
        serves(&server, "localhost").await,
        "the default tenant serves"
    );
    drop(server);
    assert_eq!(stranded.stranded_on().await, left_in_place());

    // Once its database takes the rows, the next start moves them and
    // serves it.
    execute_file(&stranded.second(), "DROP TRIGGER refuse_archive_writes").await;
    let server = stranded.start();
    assert!(serves(&server, "second.test").await);
    drop(server);
    assert_eq!(stranded.stranded_on().await, moved());
}

#[tokio::test]
async fn a_tenant_a_running_server_opens_has_its_rows_moved_before_it_serves() {
    let stranded = Stranded::new().await;
    // The tenant is opened by the running server, not at its start, and
    // its database first refuses the rows.
    let manifest = stranded.withhold_second();
    execute_file(&stranded.second(), REFUSE_ARCHIVE_WRITES).await;
    let server = stranded.start();
    assert!(!serves(&server, "second.test").await);
    std::fs::write(stranded.second_manifest(), &manifest).expect("restore manifest");
    assert!(
        !serves_within(&server, "second.test", Duration::from_secs(3)).await,
        "a tenant whose stranded rows did not move is not served"
    );
    drop(server);
    assert_eq!(stranded.stranded_on().await, left_in_place());

    execute_file(&stranded.second(), "DROP TRIGGER refuse_archive_writes").await;
    let manifest = stranded.withhold_second();
    let server = stranded.start();
    assert!(!serves(&server, "second.test").await);
    std::fs::write(stranded.second_manifest(), &manifest).expect("restore manifest");
    assert!(
        serves_within(&server, "second.test", Duration::from_secs(15)).await,
        "the tenant is served once its rows moved"
    );
    drop(server);
    assert_eq!(stranded.stranded_on().await, moved());
}

#[tokio::test]
async fn a_tenant_disabled_at_startup_is_served_once_its_database_takes_the_rows() {
    let stranded = Stranded::new().await;
    // The database refuses the rows for the start, then takes them; the
    // tenants directory does not change.
    let until = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs()
        + 10;
    execute_file(&stranded.second(), &refuse_archive_writes_until(until)).await;

    let server = stranded.start();
    assert!(
        !serves(&server, "second.test").await,
        "a tenant whose stranded rows did not move is disabled"
    );
    assert!(
        serves_within(&server, "second.test", Duration::from_secs(60)).await,
        "the server retries the disabled tenant and serves it once its rows moved"
    );
    drop(server);
    assert_eq!(stranded.stranded_on().await, moved());
}
