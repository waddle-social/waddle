//! A one-off move of rows stranded on the deployment's database (ADR-0022).
//!
//! Until accounts, stream management and the ingress authority moved to each
//! tenant's database, the one ingress unit of work wrote the archive, inbox
//! and offline-delivery rows of every tenant to the deployment's database
//! (the default tenant's), while a tenant with its own database read them
//! from that database. Those rows are invisible to their tenant. At startup,
//! after every tenant database's lineage is verified, each such row is copied
//! to the database of the tenant that owns it and then deleted from the
//! deployment's.
//!
//! What moves, and why ([`MOVED_TABLES`]): the rows the tenant now reads on
//! its own database and nothing else ever reads or drains on the
//! deployment's: `mam_messages`, `inbox_entries` and `pending_delivery`;
//! the rooms extension bots post in (`extension_bot_rooms`, read for a
//! room's XEP-0030 bot listing and its destruction); and the tenant's
//! XEP-0060 services, PEP included (`pubsub_nodes` and, after them, the
//! `pubsub_owner_configured`, `pubsub_affiliations`, `pubsub_subscriptions`
//! and `pubsub_items` that name a node, and `pubsub_push_publications`).
//! So do the tenant's rooms (`channels`) and their outstanding invitations
//! (`muc_pending_invites`): the owner form, the room list and the invitation
//! ledger wrote them to the deployment's database, while joining, the
//! administrators' commands and the calendar used the tenant's.
//! A row belongs to the tenant at the domain of its owning address (archive,
//! inbox owner, recipient, room, node owner or service), resolved like every
//! other address. A row at no served tenant stays where it is and is logged;
//! nothing is dropped.
//!
//! What stays: the ingress journal (`ingress_*`, `sm_ingress_appends`,
//! `p21_receipt_operation_results`) belongs to the authority that admitted
//! the work, whose effects it already committed on the deployment's
//! database; it keeps retiring there, its insert guards refuse a copied row
//! that carries an owner decision, and its effect payloads embed archive
//! ordinals of the deployment's archive. Stream-management state (`sm_*`,
//! `account_resource_bindings`) also stays: a stranded session cannot be
//! resumed on its tenant, so it expires on the deployment's store, whose sweep
//! promotes its unacknowledged stanzas into the recipient tenant's offline
//! store. Accounts and sign-in state are re-established on the tenant by
//! signing in again.
//!
//! Serving: a tenant is served only once every one of its stranded rows has
//! moved. A tenant whose move fails is not served, like one whose database
//! does not open ([`RowMoveReport::unmoved`]); otherwise its live writes
//! would take archive ordinals and inbox rows its older stranded rows then
//! arrive behind. The move runs before a tenant is first served, at startup
//! and when a running server opens a tenant.
//!
//! Crash safety: there is no transaction across two databases. Each batch is
//! copied in one transaction on the tenant's database keyed by the row's own
//! identity, checked there, and only then deleted from the deployment's
//! database in a second transaction. A crash between the two leaves the rows
//! on both; the next start copies nothing new for them (an archive or
//! offline row conflicts, an inbox row is identical) and deletes them. A
//! table's rows are read in their order, so a batch never runs ahead of one
//! that is not yet deleted.
//!
//! Inbox conflicts: a tenant that served on its own database before this
//! move existed may hold a live row for a conversation that also has a
//! stranded one. The two are merged rather than one dropped: the more
//! recently updated row's last message, preview and kind win, unread and
//! reply counts add up (they count disjoint messages, each archived on one
//! database), and the tenant's read position stays: it is an ordinal of the
//! tenant's archive, while the stranded one is of the deployment's
//! numbering, which the move may have shifted.
//!
//! Each inbox row is merged once: the copy that writes it records the
//! stranded row's key and content in `inbox_entry_moves` on the tenant's
//! database, in the same transaction, and a row already recorded there is
//! not written again. A crash between a merge and its delete therefore leaves
//! the next run only the delete. The record is dropped once the row is
//! deleted from the deployment's database; a crash before that leaves at
//! most one record per conversation the move ever took, which matches no
//! stranded row and is dropped when that conversation's row is next moved.
//!
//! PubSub conflicts: a tenant may have created the same node since, as a PEP
//! node is on first publish. The tenant's node keeps its configuration and
//! the affiliations it holds; a stranded affiliation of another entity is
//! added, and so is a stranded owner-configured mark (it only stops the
//! server loosening a legacy avatar node's access model, so keeping it is
//! the stricter outcome). A stranded subscription is dropped when the
//! tenant holds one for the same subscriber, as subscribing again keeps the
//! existing one. Items merge by item id, which moves unchanged (XEP-0060
//! clients hold it): an item the tenant lacks is added, and of an item on
//! both the more recently published (`published_at_ms`) wins, the tenant's on a tie.
//! A push service's publication revision keeps the higher of the two, as
//! its writer does, so an older publication cannot replace a newer one;
//! taking the higher twice is taking it once.
//!
//! Room conflicts: a tenant may hold a row for the same room, from an
//! administrator's command or from seeding its declared rooms. The tenant's
//! row stays, with the stricter of the two settings of who may enter, find
//! and pin: members only if either is, public only if both are, pinning for
//! administrators only if either says so, the waiting-room level that holds
//! more people, and the stranded password, which is the one the owner set, if
//! there is one. Neither row's `updated_at` decides, as seeding writes it at
//! every start. Taking the stricter twice is taking
//! it once, so this merge needs no record. Each room merged is logged by its
//! id, never with its password, and with both types when its type changes.
//!
//! A room's type is an access setting too. Only an announcement room keeps
//! those without a standing in it from posting, so a stranded `announcement`
//! makes the tenant's `text` room one. Any other type of the tenant's stays:
//! - `announcement` is the strictest already.
//! - `forum` stays a forum even under a stranded `announcement`. In a forum
//!   anyone who may enter may post.
//! - `group-dm` and `meeting` take nothing from a stranded row. Only members
//!   enter them, and members may post in an announcement room as well.
//!
//! A stranded `group-dm` or `meeting` row means members only and not listed,
//! whatever its columns say, and the merge reads it so. Stranded `text` and
//! `forum` rows restrict nothing by their type.
//!
//! A stranded `meeting` row without its event stays where it is and is
//! logged. Meeting rooms are made on the tenant's database only, so such a row
//! is what an owner form left of a room whose real row is, or was, the
//! tenant's: moved on its own it would be a room without an event, which the
//! meeting store refuses to read.
//!
//! Deleting a room deletes the rows of `messages` naming it
//! (`ON DELETE CASCADE`). Nothing writes that table any more, but a database
//! migrated from an older server can hold some. A room that has any is not
//! deleted, and its tenant is not served, until someone decides what to do
//! with them ([`MovedTable::cascade_guard`]).
//!
//! PubSub order: `seq` orders a node's items, and an owner's publishes
//! across its nodes; it is unique across the database and never shown to a
//! client. A moved item takes a fresh number, and once a batch is written
//! the owner's items are numbered in publication order (`published_at_ms`,
//! then their previous order): those already in order keep their numbers,
//! and from the first that is not, the rest take numbers above every one in
//! use. A stranded item thus sorts among the tenant's by when it was
//! published. Each node an item went to is then trimmed to its `max_items`
//! by the publish path's own trim, dropping its oldest items, the tenant's
//! included. Each item is merged once, as an inbox row is: the copy records
//! it in `pubsub_item_moves`.
//!
//! A node leaves the deployment's database only after the rows naming it
//! moved ([`Pass`]): its delete there cascades to them.
//!
//! Archive order: `archive_seq` orders an archive (XEP-0313) and is unique
//! per archive; clients hold the archive's stanza ids (`id`, XEP-0359), never
//! the ordinal, and the ids move unchanged. A moved row keeps its ordinal
//! when it is above every ordinal the tenant's archive has issued (an archive
//! the tenant never wrote keeps all of its ordinals). Otherwise it takes the
//! next ordinal after the tenant's, in the order the deployment archived it.
//! The tenant's own rows are never renumbered: their ordinals are held by
//! inbox read positions and ingress effect payloads. A moved message then
//! sorts after what the tenant archived since the fix, which is also where a
//! client catching up with "after the last id I have" finds it.
//!
//! Once a tenant's rows are moved, a start costs one index seek per distinct
//! owner of each table.

use std::collections::{BTreeMap, BTreeSet};

use jid::BareJid;
use tracing::{info, warn};
use waddle_broker_core::identity::TenantId;

use crate::db::{Database, DatabaseError, Value, WriteTransaction};

/// Rows copied and deleted per transaction pair.
const BATCH: usize = 200;

/// A table whose stranded rows move to their owner's tenant.
struct MovedTable {
    name: &'static str,
    /// The column holding the address of the row's owner.
    owner: &'static str,
    /// The columns identifying a row, for checking and deleting it.
    key: &'static [&'static str],
    /// The order rows of one owner are moved in.
    order_by: &'static str,
    /// Columns written as the given SQL expression instead of their value:
    /// state the destination assigns or that names the deployment's sessions.
    reset: &'static [(&'static str, &'static str)],
    /// The archive ordinal column, renumbered after the tenant's ordinals.
    archive_seq: Option<&'static str>,
    /// What the copy does with a row the tenant already holds.
    on_conflict: &'static str,
    /// Where the tenant records the rows it took, when writing one twice is
    /// not a no-op.
    ledger: Option<Ledger>,
    /// Columns on which a row the tenant holds stands for a stranded one: a
    /// stranded row matching one of the tenant's on all of them is not
    /// copied. Empty when only the key identifies a row.
    held_by: &'static [&'static str],
    /// What the tenant's database does once a batch is written, in the
    /// batch's transaction.
    settle: Option<Settle>,
    /// What this pass over the table does.
    pass: Pass,
    /// Which of an owner's rows, as an SQL condition, stay where they are.
    stays: Option<&'static str>,
    /// Looks up, by a row's key, what deleting that row from the
    /// deployment's database would delete with it. The delete is refused
    /// while it finds anything.
    cascade_guard: Option<&'static str>,
    /// Log each row merged into one the tenant holds, by its key, with this
    /// column before and after when the merge changed it.
    log_merged: Option<&'static str>,
}

/// What a pass over a moved table does with its stranded rows.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pass {
    /// Copy each row, then delete it from the deployment's database.
    Move,
    /// Copy each row and leave it on the deployment's database, paging by
    /// `order_by` (one column, unique per owner). Rows of later tables name
    /// it, and deleting it would delete them with it (`ON DELETE CASCADE`)
    /// before they moved; a [`Pass::Delete`] after them deletes it.
    Copy,
    /// Delete the rows a [`Pass::Copy`] copied once the tenant's database
    /// holds them.
    Delete,
}

/// Work on the tenant's database after a batch of an owner's rows is
/// written.
#[derive(Clone, Copy)]
enum Settle {
    /// Number the owner's PubSub items in publication order and trim each
    /// node the batch wrote to to its `max_items` ([`settle_pubsub_items`]).
    PubSubItems,
}

/// A table moved with no more than its key: a row the tenant already holds
/// is the same row, copied before.
const fn moved(
    name: &'static str,
    owner: &'static str,
    key: &'static [&'static str],
    order_by: &'static str,
) -> MovedTable {
    MovedTable {
        name,
        owner,
        key,
        order_by,
        reset: &[],
        archive_seq: None,
        on_conflict: KEEP_TENANT_ROW,
        ledger: None,
        held_by: &[],
        settle: None,
        pass: Pass::Move,
        stays: None,
        cascade_guard: None,
        log_merged: None,
    }
}

/// A table on the tenant's database recording, under a moved row's key, the
/// content of the row it took, written in the copy's transaction.
struct Ledger {
    name: &'static str,
    /// The columns, beyond the key, identifying the content taken.
    fingerprint: &'static [&'static str],
}

/// A row the tenant already holds is the same row, copied before.
const KEEP_TENANT_ROW: &str = "ON CONFLICT DO NOTHING";

/// Merge a stranded inbox row into the tenant's row for the same
/// conversation (see the module documentation).
const MERGE_INBOX_ROW: &str = "ON CONFLICT (user_jid, partner_jid, thread_id) DO UPDATE SET \
    kind = CASE WHEN excluded.last_updated > inbox_entries.last_updated THEN excluded.kind ELSE inbox_entries.kind END, \
    last_stanza_id = CASE WHEN excluded.last_updated > inbox_entries.last_updated THEN excluded.last_stanza_id ELSE inbox_entries.last_stanza_id END, \
    preview = CASE WHEN excluded.last_updated > inbox_entries.last_updated THEN excluded.preview ELSE inbox_entries.preview END, \
    author = CASE WHEN excluded.last_updated > inbox_entries.last_updated THEN COALESCE(excluded.author, inbox_entries.author) ELSE COALESCE(inbox_entries.author, excluded.author) END, \
    last_updated = MAX(excluded.last_updated, inbox_entries.last_updated), \
    unread = inbox_entries.unread + excluded.unread, \
    reply_count = inbox_entries.reply_count + excluded.reply_count, \
    thread_title = COALESCE(inbox_entries.thread_title, excluded.thread_title), \
    call_thread_kind = COALESCE(inbox_entries.call_thread_kind, excluded.call_thread_kind), \
    call_thread_media = COALESCE(inbox_entries.call_thread_media, excluded.call_thread_media), \
    call_ended_at = COALESCE(inbox_entries.call_ended_at, excluded.call_ended_at), \
    call_duration = COALESCE(inbox_entries.call_duration, excluded.call_duration)";

/// Merge a stranded PubSub item into the tenant's item of the same id: the
/// more recently published wins, the tenant's on a tie. `seq` is the
/// tenant's ([`Settle::PubSubItems`]).
const MERGE_PUBSUB_ITEM: &str = "ON CONFLICT (owner_jid, node_name, item_id) DO UPDATE SET \
    payload_xml = excluded.payload_xml, \
    publisher_jid = excluded.publisher_jid, \
    published_at_ms = excluded.published_at_ms \
    WHERE excluded.published_at_ms > pubsub_items.published_at_ms";

/// Keep the higher publication revision of a push service's node, as its
/// writer does: an older publication never replaces a newer one.
const KEEP_LATEST_PUSH_REVISION: &str = "ON CONFLICT (service_jid, node_name) DO UPDATE SET \
    revision = excluded.revision, \
    job_token = excluded.job_token, \
    payload_hash = excluded.payload_hash \
    WHERE excluded.revision > pubsub_push_publications.revision";

/// Merge a stranded room into the tenant's row for it: the stricter access
/// settings win (see the module documentation).
const MERGE_ROOM: &str = "ON CONFLICT (tenant_id, id) DO UPDATE SET \
    channel_type = CASE WHEN excluded.channel_type = 'announcement' AND channels.channel_type = 'text' THEN 'announcement' ELSE channels.channel_type END, \
    members_only = MAX(excluded.members_only, channels.members_only, excluded.channel_type IN ('group-dm', 'meeting')), \
    public_room = MIN(excluded.public_room, channels.public_room, excluded.channel_type NOT IN ('group-dm', 'meeting')), \
    room_secret_hash = COALESCE(excluded.room_secret_hash, channels.room_secret_hash), \
    pin_permission = CASE WHEN excluded.pin_permission = 'admins-only' THEN excluded.pin_permission ELSE channels.pin_permission END, \
    waiting_room_level = CASE \
        WHEN 'everyone' IN (excluded.waiting_room_level, channels.waiting_room_level) THEN 'everyone' \
        WHEN 'outsiders' IN (excluded.waiting_room_level, channels.waiting_room_level) THEN 'outsiders' \
        ELSE 'off' END \
    WHERE channels.channel_type NOT IN ('group-dm', 'meeting')";

/// The key of a PubSub node and of the rows naming one.
const PUBSUB_NODE: &[&str] = &["owner_jid", "node_name"];

/// PubSub nodes, a node the tenant holds keeping its configuration.
const PUBSUB_NODES: MovedTable = moved("pubsub_nodes", "owner_jid", PUBSUB_NODE, "node_name");

/// The key of a PubSub item: its id is stable, its `seq`
/// is not.
const PUBSUB_ITEM: &[&str] = &["owner_jid", "node_name", "item_id"];

/// The moved tables, parents first: an offline row names an archived
/// message, and a PubSub affiliation, subscription or item names a node,
/// which therefore leaves the deployment's database only after them.
const MOVED_TABLES: &[MovedTable] = &[
    MovedTable {
        archive_seq: Some("archive_seq"),
        ..moved("mam_messages", "room_jid", &["id"], "archive_seq")
    },
    MovedTable {
        on_conflict: MERGE_INBOX_ROW,
        ledger: Some(Ledger {
            name: "inbox_entry_moves",
            fingerprint: &["last_stanza_id", "last_updated", "unread", "reply_count"],
        }),
        ..moved(
            "inbox_entries",
            "user_jid",
            &["user_jid", "partner_jid", "thread_id"],
            "partner_jid, thread_id",
        )
    },
    MovedTable {
        // The tenant's insert trigger allocates the recovery ordinal, and a
        // claim or flush names a session of the deployment's: the row is
        // offered again as an offline stanza on the tenant.
        reset: &[
            ("notification_recovery_ordinal", "NULL"),
            ("flushed_in_session", "NULL"),
            ("outbound_sequence", "NULL"),
            ("claimed_at_ms", "NULL"),
            ("claim_token", "NULL"),
            ("claim_offered", "0"),
        ],
        ..moved(
            "pending_delivery",
            "recipient_jid",
            &["row_id"],
            "notification_recovery_ordinal IS NULL, notification_recovery_ordinal, row_id",
        )
    },
    moved(
        "extension_bot_rooms",
        "room_jid",
        &["tenant_id", "room_jid", "plugin_id"],
        "tenant_id, plugin_id",
    ),
    MovedTable {
        on_conflict: MERGE_ROOM,
        stays: Some("channel_type = 'meeting' AND meeting_event_id IS NULL"),
        cascade_guard: Some(
            "SELECT 1 FROM messages WHERE tenant_id = ? AND channel_id = ? LIMIT 1",
        ),
        log_merged: Some("channel_type"),
        ..moved("channels", "tenant_id", &["tenant_id", "id"], "id")
    },
    moved(
        "muc_pending_invites",
        "room_jid",
        &["room_jid", "invitee_jid", "inviter_jid"],
        "invitee_jid, inviter_jid",
    ),
    MovedTable {
        pass: Pass::Copy,
        ..PUBSUB_NODES
    },
    moved(
        "pubsub_owner_configured",
        "owner_jid",
        PUBSUB_NODE,
        "node_name",
    ),
    moved(
        "pubsub_affiliations",
        "owner_jid",
        &["owner_jid", "node_name", "entity_jid"],
        "node_name, entity_jid",
    ),
    MovedTable {
        held_by: &["owner_jid", "node_name", "subscriber_jid"],
        ..moved(
            "pubsub_subscriptions",
            "owner_jid",
            &["owner_jid", "node_name", "subid"],
            "node_name, subid",
        )
    },
    MovedTable {
        // The tenant's database numbers the item ([`Settle::PubSubItems`]).
        reset: &[("seq", "NULL")],
        on_conflict: MERGE_PUBSUB_ITEM,
        ledger: Some(Ledger {
            name: "pubsub_item_moves",
            fingerprint: &["published_at_ms"],
        }),
        settle: Some(Settle::PubSubItems),
        ..moved("pubsub_items", "owner_jid", PUBSUB_ITEM, "seq")
    },
    MovedTable {
        pass: Pass::Delete,
        ..PUBSUB_NODES
    },
    MovedTable {
        on_conflict: KEEP_LATEST_PUSH_REVISION,
        ..moved(
            "pubsub_push_publications",
            "service_jid",
            &["service_jid", "node_name"],
            "node_name",
        )
    },
];

/// A tenant database rows may move into: verified as this deployment's.
pub struct RowMoveTarget {
    pub tenant_id: TenantId,
    pub db: Database,
}

/// What one run did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RowMoveReport {
    /// Rows written to a tenant's database (inserted, or merged into the
    /// tenant's inbox row) and deleted from the deployment's.
    pub moved: u64,
    /// Rows the tenant already held (an earlier interrupted run, or the same
    /// row written since), deleted from the deployment's database.
    pub already_present: u64,
    /// Rows left in place: their owner is at no tenant with its own database,
    /// or they are no use to the tenant ([`MovedTable::stays`]).
    pub left_in_place: u64,
    /// Owners whose move failed; their remaining rows are left in place.
    pub failed_owners: u64,
    /// Targets some of whose rows did not move. None of them may be served.
    pub unmoved: BTreeSet<TenantId>,
}

impl RowMoveReport {
    /// Every target is left unmoved: the move could not run at all.
    fn fail_all(&mut self, targets: &[RowMoveTarget]) {
        self.failed_owners += 1;
        self.unmoved
            .extend(targets.iter().map(|target| target.tenant_id.clone()));
    }
}

fn quote(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

fn collect(mut rows: crate::db::Rows, width: usize) -> Result<Vec<Vec<Value>>, DatabaseError> {
    let mut out = Vec::new();
    while let Some(row) = rows.next_row() {
        out.push((0..width).map(|i| row.value(i)).collect::<Result<_, _>>()?);
    }
    Ok(out)
}

/// The statements one table is moved with.
#[derive(Clone)]
struct TablePlan {
    table: &'static MovedTable,
    select: String,
    /// The next page of a [`Pass::Copy`], after the last row's `order_by`.
    select_after: String,
    page_position: Option<usize>,
    insert: String,
    exists: String,
    /// Reads the [`MovedTable::log_merged`] column of a row by its key.
    logged: Option<String>,
    delete: String,
    width: usize,
    key_positions: Vec<usize>,
    seq_position: Option<usize>,
    ledger: Option<LedgerPlan>,
    held: Option<Probe>,
}

/// A lookup on the tenant's database of a table's rows matching some of a
/// moved row's columns.
#[derive(Clone)]
struct Probe {
    sql: String,
    /// The positions of the matched columns in a moved row.
    positions: Vec<usize>,
}

impl Probe {
    fn new(
        table: &str,
        columns: &[&str],
        position: impl Fn(&str) -> Result<usize, DatabaseError>,
    ) -> Result<Self, DatabaseError> {
        Ok(Self {
            sql: format!("SELECT 1 FROM {} WHERE {}", quote(table), matching(columns)),
            positions: columns
                .iter()
                .map(|column| position(column))
                .collect::<Result<_, _>>()?,
        })
    }

    fn values_of(&self, row: &[Value]) -> Vec<Value> {
        self.positions.iter().map(|&i| row[i].clone()).collect()
    }

    /// Whether the tenant holds a row matching `row`.
    fn finds(
        &self,
        tx: &mut WriteTransaction<'_, '_>,
        row: &[Value],
    ) -> Result<bool, DatabaseError> {
        let rows = tx.query(&self.sql, self.values_of(row))?;
        Ok(!collect(rows, 1)?.is_empty())
    }
}

/// The statements of a [`Ledger`].
#[derive(Clone)]
struct LedgerPlan {
    /// Whether a row's key and fingerprint are recorded.
    taken: Probe,
    /// Record a row's key and fingerprint.
    record: String,
    /// Drop the record under a row's key.
    forget: String,
}

impl LedgerPlan {
    fn new(
        table: &MovedTable,
        ledger: &Ledger,
        position: impl Fn(&str) -> Result<usize, DatabaseError>,
    ) -> Result<Self, DatabaseError> {
        let columns: Vec<&str> = table
            .key
            .iter()
            .chain(ledger.fingerprint)
            .copied()
            .collect();
        let name = quote(ledger.name);
        let set = ledger
            .fingerprint
            .iter()
            .map(|column| format!("{0} = excluded.{0}", quote(column)))
            .collect::<Vec<_>>()
            .join(", ");
        Ok(Self {
            taken: Probe::new(ledger.name, &columns, position)?,
            record: format!(
                "{} ON CONFLICT ({}) DO UPDATE SET {set}",
                insert_into(&name, &columns),
                column_list(table.key),
            ),
            forget: format!("DELETE FROM {name} WHERE {}", matching(table.key)),
        })
    }
}

/// What copying one batch wrote.
struct Copied {
    /// Rows written: inserted, or merged into the tenant's.
    written: u64,
    /// The keys of the written rows the tenant's database still holds (a
    /// trimmed PubSub node no longer holds its oldest).
    kept: Vec<Vec<Value>>,
    /// The written rows merged into the tenant's, when the table logs them.
    merged: Vec<Merged>,
}

/// A row merged into the tenant's, with its [`MovedTable::log_merged`] column
/// as the tenant held it and as the merge left it.
struct Merged {
    key: Vec<Value>,
    before: Value,
    after: Value,
}

/// The quoted `columns`, comma separated.
fn column_list(columns: &[impl AsRef<str>]) -> String {
    columns
        .iter()
        .map(|column| quote(column.as_ref()))
        .collect::<Vec<_>>()
        .join(", ")
}

/// `INSERT INTO table (columns) VALUES (?, ...)`.
fn insert_into(table: &str, columns: &[impl AsRef<str>]) -> String {
    format!(
        "INSERT INTO {table} ({}) VALUES ({})",
        column_list(columns),
        vec!["?"; columns.len()].join(", ")
    )
}

/// `a = ? AND b = ? ...` over `columns`.
fn matching(columns: &[&str]) -> String {
    columns
        .iter()
        .map(|column| format!("{} = ?", quote(column)))
        .collect::<Vec<_>>()
        .join(" AND ")
}

impl TablePlan {
    async fn new(source: &Database, table: &'static MovedTable) -> Result<Self, DatabaseError> {
        let info = source
            .guard()
            .await?
            .query(&format!("PRAGMA table_info({})", quote(table.name)), ())
            .await?;
        let columns: Vec<String> = collect(info, 2)?
            .into_iter()
            .filter_map(|row| match row.into_iter().nth(1) {
                Some(Value::Text(name)) => Some(name),
                _ => None,
            })
            .collect();
        let position = |name: &str| {
            columns
                .iter()
                .position(|column| column == name)
                .ok_or_else(|| {
                    DatabaseError::QueryFailed(format!("{} has no column {name}", table.name))
                })
        };
        let key_positions = table
            .key
            .iter()
            .map(|key| position(key))
            .collect::<Result<Vec<_>, _>>()?;
        let seq_position = table.archive_seq.map(position).transpose()?;
        for (column, _) in table.reset {
            position(column)?;
        }
        let selected = columns
            .iter()
            .map(|column| {
                table
                    .reset
                    .iter()
                    .find(|(reset, _)| reset == column)
                    .map_or_else(|| quote(column), |(_, expression)| (*expression).to_owned())
            })
            .collect::<Vec<_>>()
            .join(", ");
        let ledger = table
            .ledger
            .as_ref()
            .map(|ledger| LedgerPlan::new(table, ledger, position))
            .transpose()?;
        let held = (!table.held_by.is_empty())
            .then(|| Probe::new(table.name, table.held_by, position))
            .transpose()?;
        let page_position = (table.pass == Pass::Copy)
            .then(|| position(table.order_by))
            .transpose()?;
        let name = quote(table.name);
        let key_match = matching(table.key);
        let moves = table
            .stays
            .map_or_else(String::new, |stays| format!(" AND NOT ({stays})"));
        let select = |after: &str| {
            format!(
                "SELECT {selected} FROM {name} WHERE {} = ?{moves}{after} ORDER BY {} LIMIT {BATCH}",
                quote(table.owner),
                table.order_by
            )
        };
        Ok(Self {
            table,
            select: select(""),
            select_after: select(&format!(" AND {} > ?", quote(table.order_by))),
            page_position,
            insert: format!("{} {}", insert_into(&name, &columns), table.on_conflict),
            exists: format!("SELECT 1 FROM {name} WHERE {key_match}"),
            logged: table
                .log_merged
                .map(|column| format!("SELECT {} FROM {name} WHERE {key_match}", quote(column))),
            delete: format!("DELETE FROM {name} WHERE {key_match}"),
            width: columns.len(),
            key_positions,
            seq_position,
            ledger,
            held,
        })
    }

    fn key_of(&self, row: &[Value]) -> Vec<Value> {
        self.key_positions.iter().map(|&i| row[i].clone()).collect()
    }

    /// The next owner after `after` in the table's owner order, one index
    /// seek per distinct owner.
    async fn next_owner(
        &self,
        source: &Database,
        after: &str,
    ) -> Result<Option<String>, DatabaseError> {
        let owner = quote(self.table.owner);
        let rows = source
            .guard()
            .await?
            .query(
                &format!(
                    "SELECT {owner} FROM {} WHERE {owner} > ? ORDER BY {owner} LIMIT 1",
                    quote(self.table.name)
                ),
                vec![Value::Text(after.to_owned())],
            )
            .await?;
        Ok(collect(rows, 1)?
            .into_iter()
            .next()
            .and_then(|row| match row.into_iter().next() {
                Some(Value::Text(owner)) => Some(owner),
                _ => None,
            }))
    }

    /// Move every row of `owner` from `source` to `target`, batch by batch,
    /// as the table's [`Pass`] says.
    async fn move_owner(
        &self,
        source: &Database,
        target: &Database,
        owner: &str,
        report: &mut RowMoveReport,
    ) -> Result<(), DatabaseError> {
        let mut page: Option<Value> = None;
        loop {
            let mut params = vec![Value::Text(owner.to_owned())];
            params.extend(page.take());
            let select = if params.len() > 1 {
                &self.select_after
            } else {
                &self.select
            };
            let rows = source.guard().await?.query(select, params).await?;
            let batch = collect(rows, self.width)?;
            let Some(last) = batch.last() else {
                return Ok(());
            };
            if self.table.pass == Pass::Delete {
                let keys: Vec<_> = batch.iter().map(|row| self.key_of(row)).collect();
                self.verify(target, &keys).await?;
            } else {
                let copied = self.copy_batch(target, owner, &batch).await?;
                self.verify(target, &copied.kept).await?;
                for Merged { key, before, after } in &copied.merged {
                    let (table, key) = (self.table.name, key.last());
                    info!(
                        table,
                        owner,
                        ?key,
                        "merged a stranded row into the tenant's, keeping the stricter settings"
                    );
                    if before != after {
                        info!(
                            table,
                            owner,
                            ?key,
                            column = self.table.log_merged,
                            tenants = ?before,
                            stranded = ?after,
                            "took the stranded row's value, the stricter of the two"
                        );
                    }
                }
                report.moved += copied.written;
                report.already_present += batch.len() as u64 - copied.written;
            }
            if let Some(position) = self.page_position {
                page = Some(last[position].clone());
                continue;
            }
            let (delete, table) = (self.delete.clone(), self.table);
            let keys: Vec<_> = batch.iter().map(|row| self.key_of(row)).collect();
            source
                .write(move |tx| {
                    for key in keys {
                        if let Some(guard) = table.cascade_guard {
                            if !collect(tx.query(guard, key.clone())?, 1)?.is_empty() {
                                return Err(DatabaseError::QueryFailed(format!(
                                    "deleting the {} row {key:?} would delete rows that did not move",
                                    table.name
                                )));
                            }
                        }
                        tx.execute(&delete, key)?;
                    }
                    Ok::<_, DatabaseError>(())
                })
                .await?;
            self.forget(target, &batch).await;
        }
    }

    /// Drop the ledger records of `batch`, deleted from the deployment's
    /// database. A failure leaves records that match no stranded row.
    async fn forget(&self, target: &Database, batch: &[Vec<Value>]) {
        let Some(ledger) = &self.ledger else {
            return;
        };
        let forget = ledger.forget.clone();
        let keys: Vec<_> = batch.iter().map(|row| self.key_of(row)).collect();
        let forgotten = target.write(move |tx| {
            for key in keys {
                tx.execute(&forget, key)?;
            }
            Ok::<_, DatabaseError>(())
        });
        if let Err(error) = forgotten.await {
            warn!(table = self.table.name, %error, "cannot drop the record of moved rows; it is dropped when their key is next moved");
        }
    }

    /// Whether the tenant took `row` before ([`MovedTable::ledger`]) or holds
    /// one standing for it ([`MovedTable::held_by`]).
    fn skips(
        &self,
        tx: &mut WriteTransaction<'_, '_>,
        row: &[Value],
    ) -> Result<bool, DatabaseError> {
        for probe in self
            .ledger
            .iter()
            .map(|ledger| &ledger.taken)
            .chain(&self.held)
        {
            if probe.finds(tx, row)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Copy one batch in one transaction on the tenant's database. A row the
    /// tenant already holds (by any of its unique keys) is skipped, or merged
    /// into the tenant's ([`MovedTable::on_conflict`]); a row [`Self::skips`]
    /// names is skipped.
    async fn copy_batch(
        &self,
        target: &Database,
        owner: &str,
        batch: &[Vec<Value>],
    ) -> Result<Copied, DatabaseError> {
        let (plan, owner, batch) = (self.clone(), owner.to_owned(), batch.to_vec());
        target
            .write(move |tx| plan.copy_batch_in_write(tx, &owner, &batch))
            .await
    }

    fn copy_batch_in_write(
        &self,
        tx: &mut WriteTransaction<'_, '_>,
        owner: &str,
        batch: &[Vec<Value>],
    ) -> Result<Copied, DatabaseError> {
        let mut floor = match self.seq_position {
            Some(_) => archive_floor(tx, owner)?,
            None => 0,
        };
        let mut inserted = Vec::new();
        let mut merged = Vec::new();
        for row in batch {
            let mut values = row.clone();
            let mut ordinal = None;
            if let Some(position) = self.seq_position {
                let Value::Integer(original) = values[position] else {
                    return Err(DatabaseError::QueryFailed(format!(
                        "{} row of {owner} has no archive ordinal",
                        self.table.name
                    )));
                };
                let assigned = original.max(floor + 1);
                values[position] = Value::Integer(assigned);
                ordinal = Some(assigned);
            }
            if self.skips(tx, row)? {
                continue;
            }
            let before = self.logged(tx, row)?;
            if tx.execute(&self.insert, values)? > 0 {
                if let (Some(before), Some(after)) = (before, self.logged(tx, row)?) {
                    merged.push(Merged {
                        key: self.key_of(row),
                        before,
                        after,
                    });
                }
                if let Some(ledger) = &self.ledger {
                    tx.execute(&ledger.record, ledger.taken.values_of(row))?;
                }
                inserted.push(self.key_of(row));
                if let Some(assigned) = ordinal {
                    floor = assigned;
                }
            }
        }
        if self.seq_position.is_some() && floor > 0 {
            tx.execute(
                "INSERT INTO mam_archive_sequences (archive_jid, next_seq) VALUES (?, ?) ON CONFLICT (archive_jid) DO UPDATE SET next_seq = MAX(next_seq, excluded.next_seq)",
                vec![Value::Text(owner.to_owned()), Value::Integer(floor)],
            )?;
        }
        let written = inserted.len() as u64;
        if let (Some(Settle::PubSubItems), false) = (self.table.settle, inserted.is_empty()) {
            let trimmed = settle_pubsub_items(tx, owner, &inserted)?;
            inserted.retain(|key| !trimmed.contains(key));
        }
        Ok(Copied {
            written,
            kept: inserted,
            merged,
        })
    }

    /// The [`MovedTable::log_merged`] column of the tenant's row with the key
    /// of `row`, if the table logs one and the tenant holds that row.
    fn logged(
        &self,
        tx: &mut WriteTransaction<'_, '_>,
        row: &[Value],
    ) -> Result<Option<Value>, DatabaseError> {
        let Some(logged) = &self.logged else {
            return Ok(None);
        };
        let rows = collect(tx.query(logged, self.key_of(row))?, 1)?;
        Ok(rows
            .into_iter()
            .next()
            .and_then(|row| row.into_iter().next()))
    }

    /// Every inserted row is on the tenant's database after the commit.
    async fn verify(&self, target: &Database, keys: &[Vec<Value>]) -> Result<(), DatabaseError> {
        let conn = target.guard().await?;
        for key in keys {
            let rows = conn.query(&self.exists, key.clone()).await?;
            if collect(rows, 1)?.is_empty() {
                return Err(DatabaseError::QueryFailed(format!(
                    "a {} row copied to the tenant's database is not there",
                    self.table.name
                )));
            }
        }
        Ok(())
    }
}

/// The highest ordinal `archive` has issued on the tenant's database.
fn archive_floor(tx: &mut WriteTransaction<'_, '_>, archive: &str) -> Result<i64, DatabaseError> {
    let rows = tx
        .query(
            "SELECT MAX(COALESCE((SELECT next_seq FROM mam_archive_sequences WHERE archive_jid = ?), 0), COALESCE((SELECT MAX(archive_seq) FROM mam_messages WHERE room_jid = ?), 0))",
            vec![
                Value::Text(archive.to_owned()),
                Value::Text(archive.to_owned()),
            ],
        )?;
    Ok(first_integer(rows)?.unwrap_or(0))
}

/// The integer in the first column of the first of `rows`, if any.
fn first_integer(rows: crate::db::Rows) -> Result<Option<i64>, DatabaseError> {
    Ok(
        match collect(rows, 1)?
            .into_iter()
            .next()
            .and_then(|row| row.into_iter().next())
        {
            Some(Value::Integer(value)) => Some(value),
            _ => None,
        },
    )
}

/// Number `owner`'s PubSub items in publication order and trim each node
/// one of `written` ([`PUBSUB_ITEM`] keys) went to to its `max_items` (see
/// the module documentation), returning the keys of the items trimmed.
///
/// Items already in order keep their numbers: from the first one numbered
/// below an item published before it, the rest take numbers above every
/// `seq` in use, so no new number collides with another. The trim is the
/// publish path's own; like a publish, it leaves an unbounded node
/// (`max_items` 0 or `u32::MAX`) whole.
fn settle_pubsub_items(
    tx: &mut WriteTransaction<'_, '_>,
    owner: &str,
    written: &[Vec<Value>],
) -> Result<Vec<Vec<Value>>, DatabaseError> {
    let order = tx.query(
        "SELECT seq FROM pubsub_items WHERE owner_jid = ? ORDER BY published_at_ms, seq",
        vec![Value::Text(owner.to_owned())],
    )?;
    let order: Vec<Value> = collect(order, 1)?.into_iter().flatten().collect();
    let out_of_order = order.windows(2).position(|pair| match pair {
        [Value::Integer(before), Value::Integer(after)] => after < before,
        _ => false,
    });
    if let Some(first) = out_of_order {
        let top = tx.query("SELECT MAX(seq) FROM pubsub_items", ())?;
        let top = first_integer(top)?.unwrap_or(0);
        for (seq, old) in (top + 1..).zip(&order[first + 1..]) {
            tx.execute(
                "UPDATE pubsub_items SET seq = ? WHERE seq = ?",
                vec![Value::Integer(seq), old.clone()],
            )?;
        }
    }
    let address = BareJid::new(owner)
        .map_err(|error| DatabaseError::QueryFailed(format!("PubSub owner {owner}: {error}")))?;
    let nodes: BTreeSet<&str> = written
        .iter()
        .filter_map(|key| match key.get(1) {
            Some(Value::Text(node)) => Some(node.as_str()),
            _ => None,
        })
        .collect();
    let mut trimmed = Vec::new();
    for node in nodes {
        let max_items = tx.query(
            "SELECT max_items FROM pubsub_nodes WHERE owner_jid = ? AND node_name = ?",
            vec![Value::Text(owner.to_owned()), Value::Text(node.to_owned())],
        )?;
        let Some(max_items) =
            first_integer(max_items)?.and_then(|max_items| u32::try_from(max_items).ok())
        else {
            continue;
        };
        for item in
            waddle_db::pubsub_items::enforce_max_items_in_write(tx, &address, node, max_items)?
        {
            trimmed.push(vec![
                Value::Text(owner.to_owned()),
                Value::Text(node.to_owned()),
                Value::Text(item),
            ]);
        }
    }
    Ok(trimmed)
}

/// Move the rows on `deployment` (the default tenant's database) that belong
/// to a tenant of `targets` to that tenant's database. `tenant_of` names the
/// served tenant an address is at. Every target must be a tenant database
/// whose lineage is verified as this deployment's; the default tenant is
/// never a target.
pub async fn move_stranded_rows(
    deployment: &Database,
    default_tenant: &TenantId,
    targets: &[RowMoveTarget],
    tenant_of: &(dyn Fn(&BareJid) -> Option<TenantId> + Sync),
) -> RowMoveReport {
    let mut report = RowMoveReport::default();
    if targets.is_empty() {
        return report;
    }
    // An owner whose archive did not move keeps its offline rows, which name
    // archived messages, on the deployment's database with it.
    let mut failed: BTreeSet<String> = BTreeSet::new();
    for table in MOVED_TABLES {
        let plan = match TablePlan::new(deployment, table).await {
            Ok(plan) => plan,
            Err(error) => {
                warn!(table = table.name, %error, "cannot plan the move of stranded tenant rows; it and the tables after it are left in place");
                report.fail_all(targets);
                return report;
            }
        };
        let before = report.clone();
        let mut unserved: BTreeMap<String, u64> = BTreeMap::new();
        let mut after = String::new();
        loop {
            let owner = match plan.next_owner(deployment, &after).await {
                Ok(Some(owner)) => owner,
                Ok(None) => break,
                Err(error) => {
                    warn!(table = table.name, %error, "cannot list the owners of stranded tenant rows; it and the tables after it are left in place");
                    report.fail_all(targets);
                    return report;
                }
            };
            after.clone_from(&owner);
            let address = BareJid::new(&owner).ok();
            let tenant = address.as_ref().and_then(tenant_of);
            if tenant.as_ref() == Some(default_tenant) || failed.contains(&owner) {
                continue;
            }
            let Some(target) = tenant
                .as_ref()
                .and_then(|tenant| targets.iter().find(|target| target.tenant_id == *tenant))
            else {
                if table.pass == Pass::Delete {
                    // Counted by the table's copy.
                    continue;
                }
                let rows = count_owner(deployment, table, &owner, None)
                    .await
                    .unwrap_or(0);
                report.left_in_place += rows;
                let domain = address.map_or_else(|| owner.clone(), |jid| jid.domain().to_string());
                *unserved.entry(domain).or_default() += rows;
                continue;
            };
            if let Some(stays) = table.stays {
                let rows = count_owner(deployment, table, &owner, Some(stays))
                    .await
                    .unwrap_or(0);
                if rows > 0 {
                    report.left_in_place += rows;
                    warn!(table = table.name, tenant_id = %target.tenant_id, rows, "rows of no use to their tenant are left on the deployment's database");
                }
            }
            if let Err(error) = plan
                .move_owner(deployment, &target.db, &owner, &mut report)
                .await
            {
                warn!(table = table.name, tenant_id = %target.tenant_id, %error, "moving a tenant's stranded rows failed; the rest are left on the deployment's database and the tenant is not served");
                report.failed_owners += 1;
                report.unmoved.insert(target.tenant_id.clone());
                failed.insert(owner);
            }
        }
        for (domain, rows) in unserved {
            warn!(table = table.name, %domain, rows, "rows of a domain at no tenant with its own database are left on the deployment's database");
        }
        let moved = report.moved - before.moved;
        let present = report.already_present - before.already_present;
        if moved > 0 || present > 0 {
            info!(
                table = table.name,
                moved,
                already_present = present,
                "moved stranded tenant rows from the deployment's database"
            );
        }
    }
    report
}

/// How many rows of `table` `owner` has, of those meeting `condition`.
async fn count_owner(
    source: &Database,
    table: &MovedTable,
    owner: &str,
    condition: Option<&str>,
) -> Result<u64, DatabaseError> {
    let condition = condition.map_or_else(String::new, |condition| format!(" AND {condition}"));
    let rows = source
        .guard()
        .await?
        .query(
            &format!(
                "SELECT COUNT(*) FROM {} WHERE {} = ?{condition}",
                quote(table.name),
                quote(table.owner)
            ),
            vec![Value::Text(owner.to_owned())],
        )
        .await?;
    Ok(first_integer(rows)?
        .and_then(|count| u64::try_from(count).ok())
        .unwrap_or(0))
}
