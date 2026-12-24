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

/// A PubSub node of `owner` with the `access` model and `max_items`.
async fn pubsub_node(db: &Database, owner: &str, node: &str, access: &str, max_items: i64) {
    exec(
        db,
        "INSERT INTO pubsub_nodes (owner_jid, node_name, access_model, publish_model, max_items, persist_items, deliver_payloads, notify_retract, notify_delete, send_last_published_item, created_at_ms) VALUES (?, ?, ?, 'publishers', ?, 1, 1, 1, 1, 'on_sub_and_presence', 1)",
        vec![text(owner), text(node), text(access), Value::Integer(max_items)],
    )
    .await;
}

/// The item `item` of `owner`'s `node`, published at `published` with
/// `payload`, numbered after every item `db` holds, as a publish leaves it.
async fn pubsub_item(
    db: &Database,
    owner: &str,
    node: &str,
    item: &str,
    published: i64,
    payload: &str,
) {
    exec(
        db,
        "INSERT INTO pubsub_items (owner_jid, node_name, item_id, payload_xml, publisher_jid, published_at_ms) VALUES (?, ?, ?, ?, ?, ?)",
        vec![
            text(owner),
            text(node),
            text(item),
            text(payload),
            text(owner),
            Value::Integer(published),
        ],
    )
    .await;
}

async fn pubsub_subscription(db: &Database, owner: &str, subid: &str, subscriber: &str) {
    exec(
        db,
        "INSERT INTO pubsub_subscriptions (owner_jid, node_name, subid, subscriber_jid, state, created_at_ms) VALUES (?, 'feed', ?, ?, 'subscribed', 1)",
        vec![text(owner), text(subid), text(subscriber)],
    )
    .await;
}

async fn pubsub_affiliation(db: &Database, owner: &str, entity: &str, affiliation: &str) {
    exec(
        db,
        "INSERT INTO pubsub_affiliations (owner_jid, node_name, entity_jid, affiliation, updated_at_ms) VALUES (?, 'feed', ?, ?, 1)",
        vec![text(owner), text(entity), text(affiliation)],
    )
    .await;
}

async fn bot_room(db: &Database, tenant_id: &str, room: &str) {
    exec(
        db,
        "INSERT INTO extension_bot_rooms (tenant_id, room_jid, plugin_id) VALUES (?, ?, 'polls')",
        vec![text(tenant_id), text(room)],
    )
    .await;
}

/// `dm@b.example`'s `feed` items in XEP-0060 order (`seq`, as the item
/// store reads them), each with its payload.
const FEED: &str = "SELECT item_id || ':' || payload_xml FROM pubsub_items WHERE owner_jid = 'dm@b.example' AND node_name = 'feed' ORDER BY seq";

/// The PubSub items a tenant records as taken from the deployment's database.
const ITEM_MOVES: &str = "SELECT item_id FROM pubsub_item_moves ORDER BY item_id";

/// Every PubSub and bot-room row of `owner` on `db`, one string per row.
async fn pubsub_rows(db: &Database, owner: &str) -> Vec<String> {
    strings(
        db,
        "SELECT 'node:' || node_name || ':' || access_model || ':' || max_items FROM pubsub_nodes WHERE owner_jid = ?1 \
         UNION ALL SELECT 'configured:' || node_name FROM pubsub_owner_configured WHERE owner_jid = ?1 \
         UNION ALL SELECT 'affiliation:' || entity_jid || ':' || affiliation FROM pubsub_affiliations WHERE owner_jid = ?1 \
         UNION ALL SELECT 'subscription:' || subid || ':' || subscriber_jid FROM pubsub_subscriptions WHERE owner_jid = ?1 \
         UNION ALL SELECT 'item:' || item_id FROM pubsub_items WHERE owner_jid = ?1 \
         UNION ALL SELECT 'push:' || node_name || ':' || revision FROM pubsub_push_publications WHERE service_jid = ?1 \
         UNION ALL SELECT 'bot:' || tenant_id || ':' || plugin_id FROM extension_bot_rooms WHERE room_jid = ?1 \
         ORDER BY 1",
        vec![text(owner)],
    )
    .await
}

#[tokio::test]
async fn bot_rooms_and_pubsub_services_move_to_their_tenant_once() {
    let fixture = Fixture::new().await;
    let deployment = &fixture.deployment;
    // A tenant's PEP node with everything naming it, a push service's
    // publication and a room a bot posts in.
    pubsub_node(deployment, "dm@b.example", "feed", "presence", 10).await;
    exec(
        deployment,
        "INSERT INTO pubsub_owner_configured (owner_jid, node_name) VALUES ('dm@b.example', 'feed')",
        vec![],
    )
    .await;
    pubsub_affiliation(deployment, "dm@b.example", "dm@b.example", "owner").await;
    pubsub_subscription(deployment, "dm@b.example", "sub-1", "peer@b.example").await;
    pubsub_item(deployment, "dm@b.example", "feed", "first", 100, "one").await;
    pubsub_item(deployment, "dm@b.example", "feed", "second", 200, "two").await;
    exec(
        deployment,
        "INSERT INTO pubsub_push_publications (service_jid, node_name, revision, job_token, payload_hash) VALUES ('b.example', 'push-node', 3, 'job', 'hash')",
        vec![],
    )
    .await;
    bot_room(deployment, OWNED, "lobby@muc.b.example").await;
    // The default tenant's, an unserved domain's and a tenant's whose
    // database is not open.
    for owner in ["alice@default.example", "ghost@unserved.example"] {
        pubsub_node(deployment, owner, "feed", "presence", 10).await;
        pubsub_item(deployment, owner, "feed", "only", 1, "x").await;
    }
    bot_room(deployment, DEFAULT, "lobby@muc.default.example").await;
    bot_room(deployment, NO_DATABASE, "room@c.example").await;

    let report = fixture.run().await;
    assert_eq!(
        report,
        RowMoveReport {
            moved: 8,
            already_present: 0,
            left_in_place: 3,
            ..RowMoveReport::default()
        }
    );
    let feed = [
        "affiliation:dm@b.example:owner",
        "configured:feed",
        "item:first",
        "item:second",
        "node:feed:presence:10",
        "subscription:sub-1:peer@b.example",
    ];
    assert_eq!(pubsub_rows(&fixture.owned, "dm@b.example").await, feed);
    assert_eq!(
        strings(&fixture.owned, FEED, vec![]).await,
        ["first:one", "second:two"]
    );
    assert_eq!(
        pubsub_rows(&fixture.owned, "b.example").await,
        ["push:push-node:3"]
    );
    assert_eq!(
        pubsub_rows(&fixture.owned, "lobby@muc.b.example").await,
        ["bot:b.example:polls"]
    );
    for owner in ["dm@b.example", "b.example", "lobby@muc.b.example"] {
        assert!(pubsub_rows(deployment, owner).await.is_empty(), "{owner}");
    }
    assert!(strings(&fixture.owned, ITEM_MOVES, vec![]).await.is_empty());
    // Everything else stays where it is.
    for (owner, rows) in [
        (
            "alice@default.example",
            vec!["item:only", "node:feed:presence:10"],
        ),
        (
            "ghost@unserved.example",
            vec!["item:only", "node:feed:presence:10"],
        ),
        (
            "lobby@muc.default.example",
            vec!["bot:default.example:polls"],
        ),
        ("room@c.example", vec!["bot:c.example:polls"]),
    ] {
        assert_eq!(pubsub_rows(deployment, owner).await, rows, "{owner}");
        assert!(
            pubsub_rows(&fixture.owned, owner).await.is_empty(),
            "{owner}"
        );
    }

    // A second start moves nothing.
    assert_eq!(
        fixture.run().await,
        RowMoveReport {
            left_in_place: 3,
            ..RowMoveReport::default()
        }
    );
    assert_eq!(pubsub_rows(&fixture.owned, "dm@b.example").await, feed);
}

#[tokio::test]
async fn an_owner_with_more_nodes_than_a_batch_moves_every_node_with_its_items() {
    let fixture = Fixture::new().await;
    for node in 0..250 {
        let node = format!("node-{node:03}");
        pubsub_node(&fixture.deployment, "dm@b.example", &node, "open", 10).await;
        pubsub_item(&fixture.deployment, "dm@b.example", &node, "item", 1, "x").await;
    }

    let report = fixture.run().await;
    assert_eq!((report.moved, report.unmoved.len()), (500, 0));
    let count =
        "SELECT (SELECT COUNT(*) FROM pubsub_nodes) || ':' || (SELECT COUNT(*) FROM pubsub_items)";
    assert_eq!(strings(&fixture.owned, count, vec![]).await, ["250:250"]);
    assert_eq!(strings(&fixture.deployment, count, vec![]).await, ["0:0"]);
}

#[tokio::test]
async fn a_stranded_pubsub_node_merges_into_the_one_the_tenant_recreated() {
    let fixture = Fixture::new().await;
    let (owned, deployment) = (&fixture.owned, &fixture.deployment);
    // The tenant re-created the node since, with its own configuration,
    // items, owner and subscriber, and its bot already joined the room.
    pubsub_node(owned, "dm@b.example", "feed", "open", 3).await;
    pubsub_item(owned, "dm@b.example", "feed", "win", 150, "tenant-old").await;
    pubsub_item(owned, "dm@b.example", "feed", "kept", 250, "tenant").await;
    pubsub_item(owned, "dm@b.example", "feed", "shared", 300, "tenant-new").await;
    pubsub_affiliation(owned, "dm@b.example", "dm@b.example", "owner").await;
    pubsub_subscription(owned, "dm@b.example", "sub-t", "peer@b.example").await;
    bot_room(owned, OWNED, "lobby@muc.b.example").await;
    pubsub_node(deployment, "dm@b.example", "feed", "presence", 10).await;
    pubsub_item(
        deployment,
        "dm@b.example",
        "feed",
        "old",
        50,
        "stranded-oldest",
    )
    .await;
    pubsub_item(
        deployment,
        "dm@b.example",
        "feed",
        "shared",
        100,
        "stranded-old",
    )
    .await;
    pubsub_item(
        deployment,
        "dm@b.example",
        "feed",
        "win",
        350,
        "stranded-new",
    )
    .await;
    pubsub_item(
        deployment,
        "dm@b.example",
        "feed",
        "newest",
        400,
        "stranded",
    )
    .await;
    pubsub_affiliation(deployment, "dm@b.example", "dm@b.example", "member").await;
    pubsub_affiliation(deployment, "dm@b.example", "pub@b.example", "publisher").await;
    pubsub_subscription(deployment, "dm@b.example", "sub-d", "peer@b.example").await;
    pubsub_subscription(deployment, "dm@b.example", "sub-e", "friend@b.example").await;
    bot_room(deployment, OWNED, "lobby@muc.b.example").await;

    let report = fixture.run().await;
    // Written: the publisher, friend's subscription, and the items `old`
    // (then trimmed), `win` and `newest`. Already held: the node, the bot
    // room, the owner's affiliation, peer's subscription and the older
    // `shared`.
    assert_eq!(
        report,
        RowMoveReport {
            moved: 5,
            already_present: 5,
            ..RowMoveReport::default()
        }
    );
    // The tenant's node keeps its configuration, owner and subscriber; the
    // newer of each item wins, all sorted by publication, and the node keeps
    // its newest three items.
    let merged = [
        "affiliation:dm@b.example:owner",
        "affiliation:pub@b.example:publisher",
        "item:newest",
        "item:shared",
        "item:win",
        "node:feed:open:3",
        "subscription:sub-e:friend@b.example",
        "subscription:sub-t:peer@b.example",
    ];
    assert_eq!(pubsub_rows(owned, "dm@b.example").await, merged);
    let feed = ["shared:tenant-new", "win:stranded-new", "newest:stranded"];
    assert_eq!(strings(owned, FEED, vec![]).await, feed);
    assert_eq!(
        pubsub_rows(owned, "lobby@muc.b.example").await,
        ["bot:b.example:polls"]
    );
    for owner in ["dm@b.example", "lobby@muc.b.example"] {
        assert!(pubsub_rows(deployment, owner).await.is_empty(), "{owner}");
    }

    assert_eq!(fixture.run().await, RowMoveReport::default());
    assert_eq!(strings(owned, FEED, vec![]).await, feed);
}

#[tokio::test]
async fn a_pubsub_merge_interrupted_before_its_delete_merges_once() {
    let fixture = Fixture::new().await;
    let (owned, deployment) = (&fixture.owned, &fixture.deployment);
    pubsub_node(owned, "dm@b.example", "feed", "open", 2).await;
    pubsub_item(owned, "dm@b.example", "feed", "mine", 300, "tenant").await;
    pubsub_node(deployment, "dm@b.example", "feed", "open", 10).await;
    pubsub_item(
        deployment,
        "dm@b.example",
        "feed",
        "old",
        100,
        "stranded-old",
    )
    .await;
    pubsub_item(deployment, "dm@b.example", "feed", "mine", 200, "stranded").await;
    pubsub_item(
        deployment,
        "dm@b.example",
        "feed",
        "newer",
        400,
        "stranded-new",
    )
    .await;
    // The run stops after the tenant's copy commits and before the
    // deployment's delete, as a crash between the two would.
    exec(
        deployment,
        "CREATE TRIGGER refuse_item_deletes BEFORE DELETE ON pubsub_items BEGIN SELECT RAISE(ABORT, 'item deletes refused'); END",
        vec![],
    )
    .await;
    let interrupted = fixture.run().await;
    assert_eq!(
        interrupted.unmoved.into_iter().collect::<Vec<_>>(),
        [tenant(OWNED)]
    );
    let merged_once = ["mine:tenant", "newer:stranded-new"];
    assert_eq!(strings(owned, FEED, vec![]).await, merged_once);
    assert_eq!(strings(owned, ITEM_MOVES, vec![]).await, ["newer", "old"]);
    // The node stays with its items on the deployment's database.
    assert_eq!(
        pubsub_rows(deployment, "dm@b.example").await,
        ["item:mine", "item:newer", "item:old", "node:feed:open:10"]
    );

    // The next start finds the items taken: it only deletes them, then the
    // node.
    exec(deployment, "DROP TRIGGER refuse_item_deletes", vec![]).await;
    let recovered = fixture.run().await;
    assert_eq!(
        (
            recovered.moved,
            recovered.already_present,
            recovered.unmoved.len()
        ),
        (0, 4, 0)
    );
    assert_eq!(strings(owned, FEED, vec![]).await, merged_once);
    assert!(pubsub_rows(deployment, "dm@b.example").await.is_empty());
    assert!(strings(owned, ITEM_MOVES, vec![]).await.is_empty());

    assert_eq!(fixture.run().await, RowMoveReport::default());
    assert_eq!(strings(owned, FEED, vec![]).await, merged_once);
}

/// A room of `b.example` as a catalog row holds it.
struct Room {
    id: &'static str,
    name: &'static str,
    channel_type: &'static str,
    members_only: bool,
    public: bool,
    secret: Option<&'static str>,
    pin: &'static str,
}

/// An ordinary room anyone may enter, find and pin in.
const OPEN_ROOM: Room = Room {
    id: "lab",
    name: "Lab",
    channel_type: "text",
    members_only: false,
    public: true,
    secret: None,
    pin: "anyone",
};

async fn catalog(db: &Database, room: Room) {
    exec(
        db,
        "INSERT INTO channels (tenant_id, id, name, channel_type, members_only, public_room, room_secret_hash, pin_permission, position, is_default) VALUES ('b.example', ?, ?, ?, ?, ?, ?, ?, 4, 0)",
        vec![
            text(room.id),
            text(room.name),
            text(room.channel_type),
            Value::Integer(i64::from(room.members_only)),
            Value::Integer(i64::from(room.public)),
            room.secret.map_or(Value::NullText, text),
            text(room.pin),
        ],
    )
    .await;
}

/// Every room on `db`: id, name, type, members only, public, password, who
/// may pin and position.
async fn catalog_of(db: &Database) -> Vec<String> {
    strings(
        db,
        "SELECT id || ' ' || name || ' ' || channel_type || ' ' || members_only || ' ' || public_room || ' ' || COALESCE(room_secret_hash, '-') || ' ' || pin_permission || ' ' || position FROM channels ORDER BY id",
        vec![],
    )
    .await
}

/// Make every delete of a room on `db` fail, as a crash before it would.
const REFUSE_ROOM_DELETES: &str = "CREATE TRIGGER refuse_room_deletes BEFORE DELETE ON channels BEGIN SELECT RAISE(ABORT, 'room deletes refused'); END";

#[tokio::test]
async fn a_room_only_the_deployment_holds_moves_with_its_password() {
    let fixture = Fixture::new().await;
    catalog(
        &fixture.deployment,
        Room {
            name: "Laboratory",
            members_only: true,
            secret: Some("hash"),
            ..OPEN_ROOM
        },
    )
    .await;
    exec(
        &fixture.deployment,
        "INSERT INTO channels (tenant_id, id, name) VALUES ('default.example', 'lab', 'Default')",
        vec![],
    )
    .await;

    let report = fixture.run().await;

    assert_eq!((report.moved, report.unmoved.len()), (1, 0));
    assert_eq!(
        catalog_of(&fixture.owned).await,
        ["lab Laboratory text 1 1 hash anyone 4"]
    );
    assert_eq!(
        strings(
            &fixture.deployment,
            "SELECT name FROM channels ORDER BY name",
            vec![]
        )
        .await,
        ["Default"],
        "the default tenant's room of the same name stays"
    );
}

#[tokio::test]
async fn a_room_on_both_databases_gets_the_stricter_access_of_the_two() {
    let strict = |id, name, secret| Room {
        id,
        name,
        members_only: true,
        public: false,
        secret,
        pin: "admins-only",
        ..OPEN_ROOM
    };
    let open = |id, name, channel_type| Room {
        id,
        name,
        channel_type,
        ..OPEN_ROOM
    };
    let fixture = Fixture::new().await;
    let (deployment, owned) = (&fixture.deployment, &fixture.owned);
    catalog(deployment, strict("a", "Stranded", Some("owners"))).await;
    catalog(owned, open("a", "Tenants", "forum")).await;
    catalog(deployment, open("b", "Stranded", "forum")).await;
    catalog(owned, strict("b", "Tenants", Some("tenants"))).await;
    catalog(deployment, strict("c", "Stranded", Some("owners"))).await;
    catalog(owned, strict("c", "Tenants", Some("tenants"))).await;
    exec(
        owned,
        "UPDATE channels SET position = 9, updated_at = '2099-01-01 00:00:00'",
        vec![],
    )
    .await;

    let report = fixture.run().await;

    assert_eq!((report.moved, report.unmoved.len()), (3, 0));
    assert_eq!(
        catalog_of(owned).await,
        [
            "a Tenants forum 1 0 owners admins-only 9",
            "b Tenants text 1 0 tenants admins-only 9",
            "c Tenants text 1 0 owners admins-only 9",
        ]
    );
    assert!(catalog_of(deployment).await.is_empty());
}

/// A room's type says who may speak in an announcement room, and who may enter
/// a group conversation or a meeting whatever the row's other columns say.
#[tokio::test]
async fn a_rooms_type_never_opens_it_when_two_rows_are_merged() {
    let fixture = Fixture::new().await;
    for (id, stranded, tenants) in [
        ("a", "announcement", "text"),
        ("b", "text", "announcement"),
        ("c", "forum", "announcement"),
        ("d", "forum", "text"),
        ("e", "text", "forum"),
        ("f", "group-dm", "text"),
        ("g", "meeting", "text"),
        ("h", "announcement", "forum"),
    ] {
        for (db, channel_type) in [(&fixture.deployment, stranded), (&fixture.owned, tenants)] {
            let room = Room {
                id,
                channel_type,
                ..OPEN_ROOM
            };
            catalog(db, room).await;
        }
    }
    exec(
        &fixture.deployment,
        "UPDATE channels SET meeting_event_id = 'event' WHERE channel_type = 'meeting'",
        vec![],
    )
    .await;

    assert!(fixture.run().await.unmoved.is_empty());

    assert_eq!(
        catalog_of(&fixture.owned).await,
        [
            "a Lab announcement 0 1 - anyone 4",
            "b Lab announcement 0 1 - anyone 4",
            "c Lab announcement 0 1 - anyone 4",
            "d Lab text 0 1 - anyone 4",
            "e Lab forum 0 1 - anyone 4",
            "f Lab text 1 0 - anyone 4",
            "g Lab text 1 0 - anyone 4",
            "h Lab announcement 0 1 - anyone 4",
        ]
    );
}

#[tokio::test]
async fn a_room_merge_interrupted_before_its_delete_comes_to_the_same() {
    let fixture = Fixture::new().await;
    let stranded = Room {
        members_only: true,
        secret: Some("owners"),
        ..OPEN_ROOM
    };
    catalog(&fixture.deployment, stranded).await;
    catalog(&fixture.owned, OPEN_ROOM).await;
    exec(&fixture.deployment, REFUSE_ROOM_DELETES, vec![]).await;
    let merged = ["lab Lab text 1 1 owners anyone 4"];

    let interrupted = fixture.run().await;
    assert!(interrupted.unmoved.contains(&tenant(OWNED)));
    assert_eq!(catalog_of(&fixture.owned).await, merged);
    assert_eq!(catalog_of(&fixture.deployment).await, merged);

    exec(
        &fixture.deployment,
        "DROP TRIGGER refuse_room_deletes",
        vec![],
    )
    .await;
    let finished = fixture.run().await;
    assert!(finished.unmoved.is_empty());
    assert_eq!(catalog_of(&fixture.owned).await, merged);
    assert!(catalog_of(&fixture.deployment).await.is_empty());
    assert_eq!(fixture.run().await, RowMoveReport::default());
}

/// The waiting-room level of each room on `db`.
async fn waiting_rooms_of(db: &Database) -> Vec<String> {
    strings(
        db,
        "SELECT id || ' ' || waiting_room_level FROM channels ORDER BY id",
        vec![],
    )
    .await
}

#[tokio::test]
async fn a_stranded_room_brings_its_waiting_room_and_never_lowers_the_tenants() {
    let fixture = Fixture::new().await;
    for (id, stranded, tenants) in [
        ("a", "off", None),
        ("b", "everyone", None),
        ("c", "everyone", Some("off")),
        ("d", "off", Some("everyone")),
        ("e", "outsiders", Some("off")),
        ("f", "off", Some("outsiders")),
        ("g", "everyone", Some("outsiders")),
        ("h", "outsiders", Some("everyone")),
        ("i", "off", Some("off")),
    ] {
        for (db, level) in [
            (&fixture.deployment, Some(stranded)),
            (&fixture.owned, tenants),
        ] {
            let Some(level) = level else { continue };
            catalog(db, Room { id, ..OPEN_ROOM }).await;
            exec(
                db,
                "UPDATE channels SET waiting_room_level = ? WHERE id = ?",
                vec![text(level), text(id)],
            )
            .await;
        }
    }

    assert!(fixture.run().await.unmoved.is_empty());

    assert_eq!(
        waiting_rooms_of(&fixture.owned).await,
        [
            "a off",
            "b everyone",
            "c everyone",
            "d everyone",
            "e outsiders",
            "f outsiders",
            "g everyone",
            "h everyone",
            "i off",
        ]
    );
}

/// The type of these rooms decides who may enter them, and a password on one
/// would shut its members out.
#[tokio::test]
async fn a_tenants_meeting_or_group_conversation_takes_nothing_from_a_stranded_row() {
    let fixture = Fixture::new().await;
    for (id, channel_type) in [("dm", "group-dm"), ("meet", "meeting")] {
        catalog(
            &fixture.deployment,
            Room {
                id,
                name: "Stranded",
                members_only: true,
                public: false,
                secret: Some("owners"),
                pin: "admins-only",
                ..OPEN_ROOM
            },
        )
        .await;
        catalog(
            &fixture.owned,
            Room {
                id,
                name: "Tenants",
                channel_type,
                ..OPEN_ROOM
            },
        )
        .await;
    }

    let report = fixture.run().await;

    assert!(report.unmoved.is_empty());
    assert_eq!(
        catalog_of(&fixture.owned).await,
        [
            "dm Tenants group-dm 0 1 - anyone 4",
            "meet Tenants meeting 0 1 - anyone 4",
        ]
    );
}

#[tokio::test]
async fn a_stranded_meeting_row_without_its_event_never_becomes_a_room() {
    let fixture = Fixture::new().await;
    catalog(
        &fixture.deployment,
        Room {
            channel_type: "meeting",
            ..OPEN_ROOM
        },
    )
    .await;

    let report = fixture.run().await;

    assert_eq!(
        report,
        RowMoveReport {
            left_in_place: 1,
            ..RowMoveReport::default()
        }
    );
    assert!(catalog_of(&fixture.owned).await.is_empty());
    assert_eq!(catalog_of(&fixture.deployment).await.len(), 1);
}

/// Deleting a room deletes the rows of `messages` naming it.
#[tokio::test]
async fn a_room_with_messages_of_an_older_server_is_not_deleted() {
    let fixture = Fixture::new().await;
    catalog(&fixture.deployment, OPEN_ROOM).await;
    exec(
        &fixture.deployment,
        "INSERT INTO messages (id, tenant_id, channel_id, author_jid, content) VALUES ('m1', 'b.example', 'lab', 'eve@b.example', 'hi')",
        vec![],
    )
    .await;

    let report = fixture.run().await;

    assert!(report.unmoved.contains(&tenant(OWNED)));
    assert_eq!(
        strings(&fixture.deployment, "SELECT id FROM messages", vec![]).await,
        ["m1"]
    );
    assert_eq!(catalog_of(&fixture.deployment).await.len(), 1);
}

#[tokio::test]
async fn outstanding_invitations_move_and_the_tenants_own_stay() {
    let fixture = Fixture::new().await;
    for (db, invitee, created_at) in [
        (&fixture.deployment, "bob@b.example", "2026-12-01"),
        (&fixture.deployment, "eve@b.example", "2026-12-01"),
        (&fixture.owned, "eve@b.example", "2026-12-09"),
    ] {
        exec(
            db,
            "INSERT INTO muc_pending_invites (room_jid, invitee_jid, inviter_jid, created_at) VALUES ('lab@muc.b.example', ?, 'amy@b.example', ?)",
            vec![text(invitee), text(created_at)],
        )
        .await;
    }

    let report = fixture.run().await;

    assert_eq!((report.moved, report.already_present), (1, 1));
    const INVITES: &str =
        "SELECT invitee_jid || ' ' || created_at FROM muc_pending_invites ORDER BY invitee_jid";
    assert_eq!(
        strings(&fixture.owned, INVITES, vec![]).await,
        ["bob@b.example 2026-12-01", "eve@b.example 2026-12-09"]
    );
    assert!(strings(&fixture.deployment, INVITES, vec![])
        .await
        .is_empty());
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

/// A room `second.test` declares is seeded at every start. The password its
/// owner set, stranded on the deployment's database, is still on it after the
/// start that moves and seeds it, and after the next.
#[tokio::test]
async fn a_declared_room_keeps_its_stranded_password_when_it_is_seeded() {
    const PASSWORD: &str = "SELECT COALESCE(room_secret_hash, '-') FROM channels WHERE tenant_id = 'second.test' AND id = 'chat'";
    let stranded = Stranded::new().await;
    execute_file(&stranded.deployment(), "INSERT INTO channels (tenant_id, id, name, room_secret_hash) VALUES ('second.test', 'chat', 'Chat', 'owners')").await;
    assert_eq!(query_file(&stranded.second(), PASSWORD).await, ["-"]);

    for _ in 0..2 {
        let server = stranded.start();
        assert!(serves(&server, "second.test").await);
        drop(server);
        assert!(query_file(&stranded.deployment(), PASSWORD)
            .await
            .is_empty());
        assert_eq!(query_file(&stranded.second(), PASSWORD).await, ["owners"]);
    }
}
