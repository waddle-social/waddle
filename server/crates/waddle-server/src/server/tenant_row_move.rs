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
//! deployment's: `mam_messages`, `inbox_entries` and `pending_delivery`.
//! A row belongs to the tenant at the domain of its owning address (archive,
//! inbox owner, recipient), resolved like every other address. A row at no
//! served tenant stays where it is and is logged; nothing is dropped.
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

use crate::db::{Database, DatabaseError, Value};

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

/// The moved tables, parents first: an offline row names an archived message.
const MOVED_TABLES: &[MovedTable] = &[
    MovedTable {
        name: "mam_messages",
        owner: "room_jid",
        key: &["id"],
        order_by: "archive_seq",
        reset: &[],
        archive_seq: Some("archive_seq"),
        on_conflict: KEEP_TENANT_ROW,
        ledger: None,
    },
    MovedTable {
        name: "inbox_entries",
        owner: "user_jid",
        key: &["user_jid", "partner_jid", "thread_id"],
        order_by: "partner_jid, thread_id",
        reset: &[],
        archive_seq: None,
        on_conflict: MERGE_INBOX_ROW,
        ledger: Some(Ledger {
            name: "inbox_entry_moves",
            fingerprint: &["last_stanza_id", "last_updated", "unread", "reply_count"],
        }),
    },
    MovedTable {
        name: "pending_delivery",
        owner: "recipient_jid",
        key: &["row_id"],
        order_by: "notification_recovery_ordinal IS NULL, notification_recovery_ordinal, row_id",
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
        archive_seq: None,
        on_conflict: KEEP_TENANT_ROW,
        ledger: None,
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
    /// Rows left in place: their owner is at no tenant with its own database.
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

async fn collect(
    mut rows: crate::db::Rows,
    width: usize,
) -> Result<Vec<Vec<Value>>, DatabaseError> {
    let mut out = Vec::new();
    while let Some(row) = rows.next().await? {
        out.push((0..width).map(|i| row.value(i)).collect::<Result<_, _>>()?);
    }
    Ok(out)
}

/// The statements one table is moved with.
struct TablePlan<'t> {
    table: &'t MovedTable,
    select: String,
    insert: String,
    exists: String,
    delete: String,
    width: usize,
    key_positions: Vec<usize>,
    seq_position: Option<usize>,
    ledger: Option<LedgerPlan>,
}

/// The statements of a [`Ledger`].
struct LedgerPlan {
    /// Whether a row's key and fingerprint are recorded.
    taken: String,
    /// Record a row's key and fingerprint.
    record: String,
    /// Drop the record under a row's key.
    forget: String,
    /// The positions of the key and then the fingerprint in a row.
    positions: Vec<usize>,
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
            taken: format!("SELECT 1 FROM {name} WHERE {}", matching(&columns)),
            record: format!(
                "{} ON CONFLICT ({}) DO UPDATE SET {set}",
                insert_into(&name, &columns),
                column_list(table.key),
            ),
            forget: format!("DELETE FROM {name} WHERE {}", matching(table.key)),
            positions: columns
                .iter()
                .map(|column| position(column))
                .collect::<Result<_, _>>()?,
        })
    }

    fn values_of(&self, row: &[Value]) -> Vec<Value> {
        self.positions.iter().map(|&i| row[i].clone()).collect()
    }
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

impl<'t> TablePlan<'t> {
    async fn new(source: &Database, table: &'t MovedTable) -> Result<Self, DatabaseError> {
        let info = source
            .guard()
            .await?
            .query(&format!("PRAGMA table_info({})", quote(table.name)), ())
            .await?;
        let columns: Vec<String> = collect(info, 2)
            .await?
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
        let name = quote(table.name);
        let key_match = matching(table.key);
        Ok(Self {
            table,
            select: format!(
                "SELECT {selected} FROM {name} WHERE {} = ? ORDER BY {} LIMIT {BATCH}",
                quote(table.owner),
                table.order_by
            ),
            insert: format!("{} {}", insert_into(&name, &columns), table.on_conflict),
            exists: format!("SELECT 1 FROM {name} WHERE {key_match}"),
            delete: format!("DELETE FROM {name} WHERE {key_match}"),
            width: columns.len(),
            key_positions,
            seq_position,
            ledger,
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
        Ok(collect(rows, 1).await?.into_iter().next().and_then(|row| {
            match row.into_iter().next() {
                Some(Value::Text(owner)) => Some(owner),
                _ => None,
            }
        }))
    }

    /// Move every row of `owner` from `source` to `target`, batch by batch.
    async fn move_owner(
        &self,
        source: &Database,
        target: &Database,
        owner: &str,
        report: &mut RowMoveReport,
    ) -> Result<(), DatabaseError> {
        loop {
            let rows = source
                .guard()
                .await?
                .query(&self.select, vec![Value::Text(owner.to_owned())])
                .await?;
            let batch = collect(rows, self.width).await?;
            if batch.is_empty() {
                return Ok(());
            }
            let inserted = self.copy_batch(target, owner, &batch).await?;
            self.verify(target, &inserted).await?;
            let mut tx = source.begin().await?;
            for row in &batch {
                tx.execute(&self.delete, self.key_of(row)).await?;
            }
            tx.commit().await?;
            self.forget(target, &batch).await;
            let moved = inserted.len() as u64;
            report.moved += moved;
            report.already_present += batch.len() as u64 - moved;
        }
    }

    /// Drop the ledger records of `batch`, deleted from the deployment's
    /// database. A failure leaves records that match no stranded row.
    async fn forget(&self, target: &Database, batch: &[Vec<Value>]) {
        let Some(ledger) = &self.ledger else {
            return;
        };
        let forgotten = async {
            let mut tx = target.begin_immediate().await?;
            for row in batch {
                tx.execute(&ledger.forget, self.key_of(row)).await?;
            }
            tx.commit().await
        };
        if let Err(error) = forgotten.await {
            warn!(table = self.table.name, %error, "cannot drop the record of moved rows; it is dropped when their key is next moved");
        }
    }

    /// Copy one batch in one transaction on the tenant's database, returning
    /// the keys of the rows it wrote. A row the tenant already holds (by any
    /// of its unique keys) is skipped, or merged into the tenant's
    /// ([`MovedTable::on_conflict`]); a row its ledger records as taken is
    /// skipped.
    async fn copy_batch(
        &self,
        target: &Database,
        owner: &str,
        batch: &[Vec<Value>],
    ) -> Result<Vec<Vec<Value>>, DatabaseError> {
        let mut tx = target.begin_immediate().await?;
        let mut floor = match self.seq_position {
            Some(_) => archive_floor(&mut tx, owner).await?,
            None => 0,
        };
        let mut inserted = Vec::new();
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
            if let Some(ledger) = &self.ledger {
                let taken = tx.query(&ledger.taken, ledger.values_of(row)).await?;
                if !collect(taken, 1).await?.is_empty() {
                    continue;
                }
            }
            if tx.execute(&self.insert, values).await? > 0 {
                if let Some(ledger) = &self.ledger {
                    tx.execute(&ledger.record, ledger.values_of(row)).await?;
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
            )
            .await?;
        }
        tx.commit().await?;
        Ok(inserted)
    }

    /// Every inserted row is on the tenant's database after the commit.
    async fn verify(&self, target: &Database, keys: &[Vec<Value>]) -> Result<(), DatabaseError> {
        let conn = target.guard().await?;
        for key in keys {
            let rows = conn.query(&self.exists, key.clone()).await?;
            if collect(rows, 1).await?.is_empty() {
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
async fn archive_floor(
    tx: &mut crate::db::Transaction<'_>,
    archive: &str,
) -> Result<i64, DatabaseError> {
    let rows = tx
        .query(
            "SELECT MAX(COALESCE((SELECT next_seq FROM mam_archive_sequences WHERE archive_jid = ?), 0), COALESCE((SELECT MAX(archive_seq) FROM mam_messages WHERE room_jid = ?), 0))",
            vec![
                Value::Text(archive.to_owned()),
                Value::Text(archive.to_owned()),
            ],
        )
        .await?;
    match collect(rows, 1)
        .await?
        .into_iter()
        .next()
        .and_then(|row| row.into_iter().next())
    {
        Some(Value::Integer(floor)) => Ok(floor),
        _ => Ok(0),
    }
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
                let rows = count_owner(deployment, table, &owner).await.unwrap_or(0);
                report.left_in_place += rows;
                let domain = address.map_or_else(|| owner.clone(), |jid| jid.domain().to_string());
                *unserved.entry(domain).or_default() += rows;
                continue;
            };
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

async fn count_owner(
    source: &Database,
    table: &MovedTable,
    owner: &str,
) -> Result<u64, DatabaseError> {
    let rows = source
        .guard()
        .await?
        .query(
            &format!(
                "SELECT COUNT(*) FROM {} WHERE {} = ?",
                quote(table.name),
                quote(table.owner)
            ),
            vec![Value::Text(owner.to_owned())],
        )
        .await?;
    Ok(
        match collect(rows, 1)
            .await?
            .into_iter()
            .next()
            .and_then(|row| row.into_iter().next())
        {
            Some(Value::Integer(count)) => u64::try_from(count).unwrap_or(0),
            _ => 0,
        },
    )
}
