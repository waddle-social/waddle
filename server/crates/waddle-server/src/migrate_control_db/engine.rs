//! Placing rows in tenants and copying them.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value as Json;
use waddle_broker_core::identity::TenantId;
use waddle_tenancy::tenant_db::Value;

use crate::config::LineageConfig;
use crate::db::lineage::{DeploymentUuid, LineageAction, LineageUuid};

use super::catalog::{spec_of, Rule, TableSpec, Treatment, CATALOG};
use super::destination::{self, Destination};
use super::error::MigrateError;
use super::schema::BaselineSchema;
use super::source::Source;
use super::tenants::{TenantMap, TenantMapSpec};

/// What the operator asked for.
#[derive(Debug, Clone)]
pub struct MigrateOptions {
    pub control_db: PathBuf,
    pub data_dir: PathBuf,
    pub tenants: TenantMapSpec,
    /// Tenant that receives rows no rule places. Without it such rows fail
    /// the run.
    pub unattributed_tenant: Option<String>,
    /// Move a destination file that already holds data aside instead of
    /// refusing.
    pub force_empty_check: bool,
    /// Skip the check for unexpired serving leases in `control.db`.
    pub assume_server_stopped: bool,
    /// Place every row and count, but write nothing.
    pub dry_run: bool,
    /// The deployment's `WADDLE_DEPLOYMENT_UUID`, which every migrated tenant
    /// file is enrolled under.
    pub deployment_uuid: DeploymentUuid,
}

/// What happened to one table.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct TableReport {
    pub table: String,
    /// `copied`, `broadcast`, `dropped` or `absent` (not in `control.db`).
    pub outcome: &'static str,
    pub source_rows: u64,
    /// Rows written per tenant.
    pub per_tenant: BTreeMap<String, u64>,
    pub placed_by_unattributed_tenant: u64,
    /// Rows no rule placed (dry run only; a real run fails).
    pub unattributed: u64,
    pub note: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct Report {
    pub dry_run: bool,
    pub tenants: Vec<String>,
    /// The lineage UUID each tenant file was enrolled under and verified
    /// with (empty on a dry run).
    pub lineage: BTreeMap<String, String>,
    pub tables: Vec<TableReport>,
}

impl Report {
    pub fn table(&self, name: &str) -> Option<&TableReport> {
        self.tables.iter().find(|report| report.table == name)
    }
}

type IndexKey = (&'static str, &'static [&'static str]);
type Indexes = HashMap<IndexKey, HashMap<Vec<String>, usize>>;

fn text_of(value: &Value) -> Option<String> {
    match value {
        Value::Text(text) => Some(text.clone()),
        Value::Integer(number) => Some(number.to_string()),
        _ => None,
    }
}

struct Placer<'a> {
    map: &'a TenantMap,
    indexes: &'a Indexes,
}

struct RowView<'a> {
    columns: &'a [String],
    values: &'a [Value],
}

impl RowView<'_> {
    fn get(&self, column: &str) -> Option<&Value> {
        self.columns
            .iter()
            .position(|name| name == column)
            .and_then(|index| self.values.get(index))
    }

    fn key(&self, columns: &[&str]) -> Option<Vec<String>> {
        columns
            .iter()
            .map(|column| self.get(column).and_then(text_of))
            .collect()
    }
}

fn json_jid(map: &TenantMap, json: &Json) -> Option<usize> {
    match json {
        Json::String(text) if text.contains('@') => map.tenant_of_jid(text),
        Json::Array(items) => items.iter().find_map(|item| json_jid(map, item)),
        Json::Object(fields) => fields.values().find_map(|item| json_jid(map, item)),
        _ => None,
    }
}

impl Placer<'_> {
    /// The tenant of the row, by the first rule that names one. A `Via` to
    /// `skip` is ignored: that index is the one being built.
    fn place(&self, rules: &[Rule], row: &RowView<'_>, skip: Option<IndexKey>) -> Option<usize> {
        rules.iter().find_map(|rule| match *rule {
            Rule::Jid(columns) => columns.iter().find_map(|column| match row.get(column)? {
                Value::Text(text) => self.map.tenant_of_jid(text),
                _ => None,
            }),
            Rule::Domain(column) => match row.get(column)? {
                Value::Text(text) => self.map.tenant_of_domain(text),
                _ => None,
            },
            Rule::Via {
                local,
                owner,
                owner_key,
            } => {
                if skip == Some((owner, owner_key)) {
                    return None;
                }
                let key = row.key(local)?;
                self.indexes.get(&(owner, owner_key))?.get(&key).copied()
            }
            Rule::JsonJid(column) => match row.get(column)? {
                Value::Text(text) => {
                    let json: Json = serde_json::from_str(text).ok()?;
                    json_jid(self.map, &json)
                }
                _ => None,
            },
            Rule::TenantScope(column) => match row.get(column)? {
                Value::Text(text) => self.map.tenant_of_scope(text),
                _ => None,
            },
        })
    }
}

fn rule_columns(rules: &[Rule]) -> Vec<&'static str> {
    let mut columns: Vec<&'static str> = Vec::new();
    for rule in rules {
        match *rule {
            Rule::Jid(list) => columns.extend(list),
            Rule::Domain(column) | Rule::JsonJid(column) | Rule::TenantScope(column) => {
                columns.push(column)
            }
            Rule::Via { local, .. } => columns.extend(local),
        }
    }
    columns
}

fn rules_of(spec: &TableSpec) -> &'static [Rule] {
    match spec.treatment {
        Treatment::Copy(rules) => rules,
        Treatment::Broadcast | Treatment::DestinationOnly | Treatment::Dropped(_) => &[],
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

fn quote(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

/// Every owner table index some rule asks for.
fn needed_indexes() -> Vec<IndexKey> {
    let mut needed: BTreeSet<(&str, Vec<&str>)> = BTreeSet::new();
    let mut keys: Vec<IndexKey> = Vec::new();
    for spec in CATALOG {
        for rule in rules_of(spec) {
            if let Rule::Via {
                owner, owner_key, ..
            } = *rule
            {
                if needed.insert((owner, owner_key.to_vec())) {
                    keys.push((owner, owner_key));
                }
            }
        }
    }
    keys
}

/// Scan the owner table of each needed index and record which tenant each
/// key belongs to. An index whose owner places rows through other indexes
/// waits for them; a cycle is cut by ignoring the unfinished index.
async fn build_indexes(
    source: &mut Source,
    map: &TenantMap,
    baseline: &BaselineSchema,
    present: &BTreeSet<String>,
) -> Result<Indexes, MigrateError> {
    let needed = needed_indexes();
    let mut indexes: Indexes = HashMap::new();
    let mut pending = needed.clone();
    while !pending.is_empty() {
        let ready: Vec<IndexKey> = {
            let strict: Vec<IndexKey> = pending
                .iter()
                .copied()
                .filter(|key| {
                    let owner_rules = spec_of(key.0).map_or(&[][..], rules_of);
                    owner_rules.iter().all(|rule| match *rule {
                        Rule::Via {
                            owner, owner_key, ..
                        } => {
                            (owner, owner_key) == *key || indexes.contains_key(&(owner, owner_key))
                        }
                        _ => true,
                    })
                })
                .collect();
            if strict.is_empty() {
                pending.clone()
            } else {
                strict
            }
        };
        for key in ready {
            pending.retain(|other| *other != key);
            let (owner, owner_key) = key;
            let mut built: HashMap<Vec<String>, usize> = HashMap::new();
            if present.contains(owner) {
                let Some(spec) = spec_of(owner) else {
                    return Err(MigrateError::Internal(format!(
                        "owner table {owner} is not in the catalog"
                    )));
                };
                let rules = rules_of(spec);
                let known = baseline.columns_of(owner).unwrap_or(&[]);
                let mut wanted: Vec<&str> = rule_columns(rules);
                wanted.extend(owner_key);
                let columns: Vec<String> = known
                    .iter()
                    .filter(|column| wanted.contains(&column.as_str()))
                    .cloned()
                    .collect();
                let placer = Placer {
                    map,
                    indexes: &indexes,
                };
                let mut rows = source.scan(owner, &columns, None).await?;
                while let Some(values) = rows.next().await? {
                    let view = RowView {
                        columns: &columns,
                        values: &values,
                    };
                    if let (Some(tenant), Some(index_key)) =
                        (placer.place(rules, &view, Some(key)), view.key(owner_key))
                    {
                        built.insert(index_key, tenant);
                    }
                }
            }
            indexes.insert(key, built);
        }
    }
    Ok(indexes)
}

struct Copier<'a> {
    map: &'a TenantMap,
    destinations: Vec<Destination>,
    /// Final `owner_decision` of ingress messages, restored once the
    /// rejections they depend on are in place.
    decisions: Vec<Vec<(String, i64)>>,
}

/// Run the migration.
pub async fn migrate(options: &MigrateOptions) -> Result<Report, MigrateError> {
    let map = TenantMap::build(&options.tenants)?;
    let fallback = match &options.unattributed_tenant {
        Some(raw) => {
            let id = waddle_broker_core::identity::TenantId::parse(raw)
                .map_err(|error| MigrateError::Usage(format!("--unattributed-tenant: {error}")))?;
            Some(map.index_of(&id).ok_or_else(|| {
                MigrateError::Usage(format!("--unattributed-tenant {raw} is not a tenant"))
            })?)
        }
        None => None,
    };
    let baseline = BaselineSchema::load().await?;
    let order = baseline.insertion_order()?;
    let mut source = Source::open(&options.control_db).await?;

    let present: BTreeSet<String> = source.tables().await?.into_iter().collect();
    let unknown: Vec<&String> = present
        .iter()
        .filter(|table| spec_of(table).is_none())
        .collect();
    if !unknown.is_empty() {
        return Err(MigrateError::Refused(format!(
            "control.db holds tables the migration catalog does not name: {unknown:?}; add them \
             to the catalog (migrate_control_db/catalog.rs) before migrating"
        )));
    }
    if !options.assume_server_stopped {
        check_no_serving_lease(&mut source, &present).await?;
    }

    // The source is held in one read transaction. Destination-only rows
    // cannot be attributed safely to a tenant, even with a fallback.
    for spec in CATALOG {
        if spec.treatment == Treatment::DestinationOnly
            && present.contains(spec.name)
            && source.count(spec.name).await? > 0
        {
            return Err(MigrateError::Refused(format!(
                "{} contains rows in control.db but is destination-only; preserve and migrate them by hand",
                spec.name
            )));
        }
    }

    // Every source column must have a destination column.
    let mut source_columns: HashMap<&'static str, Vec<String>> = HashMap::new();
    for spec in &order {
        if !present.contains(spec.name) {
            continue;
        }
        let columns = source.columns(spec.name).await?;
        let known = baseline.columns_of(spec.name).unwrap_or(&[]);
        let extra: Vec<&String> = columns.iter().filter(|c| !known.contains(c)).collect();
        if !extra.is_empty() {
            return Err(MigrateError::Refused(format!(
                "{} has columns the tenant schema lacks: {extra:?}",
                spec.name
            )));
        }
        source_columns.insert(spec.name, columns);
    }

    let indexes = build_indexes(&mut source, &map, &baseline, &present).await?;
    let placer = Placer {
        map: &map,
        indexes: &indexes,
    };

    let lineage_config = LineageConfig {
        deployment_uuid: Some(options.deployment_uuid),
        action: Some(LineageAction::Enroll),
    };
    let destinations = if options.dry_run {
        Vec::new()
    } else {
        destination::prepare(
            &options.data_dir,
            map.tenants(),
            &order,
            options.force_empty_check,
            &lineage_config,
        )
        .await?
    };
    let mut run = Run {
        source: &mut source,
        copier: Copier {
            map: &map,
            destinations,
            decisions: vec![Vec::new(); map.len()],
        },
        placer,
        source_columns,
        fallback,
        dry_run: options.dry_run,
    };
    let mut enrolled: Vec<(TenantId, LineageUuid)> = Vec::new();
    let tables = match run.run_tables(&order, &present).await {
        Ok(tables) => tables,
        Err(error) => {
            destination::abandon(run.copier.destinations).await;
            return Err(error);
        }
    };
    if !options.dry_run {
        if let Err(error) = finish(&mut run.copier, &tables).await {
            destination::abandon(run.copier.destinations).await;
            return Err(error);
        }
        enrolled = run
            .copier
            .destinations
            .iter()
            .map(|d| (d.tenant.clone(), d.lineage))
            .collect();
        destination::commit(run.copier.destinations).await?;
        // Startup verifies without an action; so does this.
        let verify_only = LineageConfig {
            deployment_uuid: Some(options.deployment_uuid),
            action: None,
        };
        destination::verify_enrolled(&options.data_dir, &enrolled, &verify_only).await?;
    }
    Ok(Report {
        dry_run: options.dry_run,
        tenants: map
            .tenants()
            .iter()
            .map(|t| t.as_str().to_owned())
            .collect(),
        lineage: enrolled
            .iter()
            .map(|(tenant, lineage)| (tenant.as_str().to_owned(), lineage.to_string()))
            .collect(),
        tables,
    })
}

/// A serving server renews a lease in `control.db`; an unexpired one means
/// the database is not at rest.
async fn check_no_serving_lease(
    source: &mut Source,
    present: &BTreeSet<String>,
) -> Result<(), MigrateError> {
    let now = now_ms();
    for (table, column) in [
        ("account_session_ending_replicas", "lease_expires_at_ms"),
        ("tenant_placement_leases", "expires_at_ms"),
    ] {
        if present.contains(table) && source.count_greater(table, column, now).await? > 0 {
            return Err(MigrateError::Refused(format!(
                "{table} holds an unexpired lease: a server is still serving from control.db. \
                 Stop it (or, once certain it is stopped, pass --assume-server-stopped)"
            )));
        }
    }
    Ok(())
}

/// The state of one run while its tables are copied.
struct Run<'a> {
    source: &'a mut Source,
    copier: Copier<'a>,
    placer: Placer<'a>,
    source_columns: HashMap<&'static str, Vec<String>>,
    fallback: Option<usize>,
    dry_run: bool,
}

impl Run<'_> {
    async fn run_tables(
        &mut self,
        order: &[&'static TableSpec],
        present: &BTreeSet<String>,
    ) -> Result<Vec<TableReport>, MigrateError> {
        let mut reports = Vec::new();
        // Dropped tables first in the report, so a reader sees what is lost.
        for spec in CATALOG {
            if let Treatment::Dropped(reason) = spec.treatment {
                let here = present.contains(spec.name);
                let rows = if here {
                    self.source.count(spec.name).await?
                } else {
                    0
                };
                reports.push(TableReport {
                    table: spec.name.to_owned(),
                    outcome: if here { "dropped" } else { "absent" },
                    source_rows: rows,
                    note: Some(reason.to_owned()),
                    ..TableReport::default()
                });
            }
        }
        for spec in order {
            if spec.treatment == Treatment::DestinationOnly {
                reports.push(TableReport {
                    table: spec.name.to_owned(),
                    outcome: "destination-only",
                    ..TableReport::default()
                });
                continue;
            }
            let Some(columns) = self.source_columns.get(spec.name).cloned() else {
                reports.push(TableReport {
                    table: spec.name.to_owned(),
                    outcome: "absent",
                    ..TableReport::default()
                });
                continue;
            };
            reports.push(self.copy_table(spec, &columns).await?);
        }
        Ok(reports)
    }

    async fn copy_table(
        &mut self,
        spec: &'static TableSpec,
        columns: &[String],
    ) -> Result<TableReport, MigrateError> {
        let Self {
            source,
            copier,
            placer,
            fallback,
            dry_run,
            ..
        } = self;
        let (fallback, dry_run) = (*fallback, *dry_run);
        let broadcast = matches!(spec.treatment, Treatment::Broadcast);
        let rules = rules_of(spec);
        let tenant_count = copier.map.len();
        let mut tallies = vec![0u64; tenant_count];
        let mut scanned = 0u64;
        let mut by_fallback = 0u64;
        let mut unattributed = 0u64;
        let mut samples: Vec<String> = Vec::new();

        let column_list = columns
            .iter()
            .map(|c| quote(c))
            .collect::<Vec<_>>()
            .join(", ");
        let marks = (1..=columns.len())
            .map(|n| format!("?{n}"))
            .collect::<Vec<_>>()
            .join(", ");
        let insert = format!(
            "INSERT INTO {} ({column_list}) VALUES ({marks})",
            quote(spec.name)
        );
        let null_at: Vec<usize> = columns
            .iter()
            .enumerate()
            .filter(|(_, column)| spec.null_columns.contains(&column.as_str()))
            .map(|(index, _)| index)
            .collect();
        let decision_at = (spec.name == "ingress_messages")
            .then(|| columns.iter().position(|c| c == "owner_decision"))
            .flatten();
        let key_at = columns.iter().position(|c| c == "message_key");

        if broadcast && !dry_run {
            for destination in &mut copier.destinations {
                destination
                    .tx()?
                    .execute(format!("DELETE FROM {}", quote(spec.name)), Vec::new())
                    .await?;
            }
        }

        let mut rows = source.scan(spec.name, columns, spec.order_by).await?;
        while let Some(mut values) = rows.next().await? {
            scanned += 1;
            let targets: Vec<usize> = if broadcast {
                (0..tenant_count).collect()
            } else {
                let view = RowView {
                    columns,
                    values: &values,
                };
                match placer.place(rules, &view, None) {
                    Some(tenant) => vec![tenant],
                    None => match fallback {
                        Some(tenant) => {
                            by_fallback += 1;
                            vec![tenant]
                        }
                        None => {
                            unattributed += 1;
                            if samples.len() < 3 {
                                samples.push(describe(rules, &view));
                            }
                            continue;
                        }
                    },
                }
            };
            for index in &null_at {
                values[*index] = Value::Null;
            }
            if let (Some(at), Some(key_at)) = (decision_at, key_at) {
                if let (Value::Integer(decision), Some(key)) =
                    (values[at].clone(), text_of(&values[key_at]))
                {
                    for tenant in &targets {
                        copier.decisions[*tenant].push((key.clone(), decision));
                    }
                }
                values[at] = Value::Null;
            }
            for tenant in targets {
                tallies[tenant] += 1;
                if !dry_run {
                    copier.destinations[tenant]
                        .tx()?
                        .execute(insert.clone(), values.clone())
                        .await?;
                }
            }
        }
        drop(rows);
        if !dry_run {
            apply_owner_decisions(copier, spec.name).await?;
        }

        let counted = source.count(spec.name).await?;
        if counted != scanned {
            return Err(MigrateError::CountMismatch(format!(
                "{}: scanned {scanned} rows but the table holds {counted}",
                spec.name
            )));
        }
        if unattributed > 0 && !dry_run {
            return Err(MigrateError::Unattributed(format!(
                "{}: {unattributed} of {scanned} rows belong to no tenant (for example {}); \
                 name a tenant for them with --unattributed-tenant after checking them",
                spec.name,
                samples.join("; ")
            )));
        }
        Ok(TableReport {
            table: spec.name.to_owned(),
            outcome: if broadcast { "broadcast" } else { "copied" },
            source_rows: scanned,
            per_tenant: copier
                .map
                .tenants()
                .iter()
                .zip(&tallies)
                .map(|(tenant, count)| (tenant.as_str().to_owned(), *count))
                .collect(),
            placed_by_unattributed_tenant: by_fallback,
            unattributed,
            note: (!samples.is_empty()).then(|| format!("for example {}", samples.join("; "))),
        })
    }
}

/// The values a row's rules look at, for an error message.
fn describe(rules: &[Rule], row: &RowView<'_>) -> String {
    let shown: Vec<String> = rule_columns(rules)
        .into_iter()
        .map(|column| {
            let value = row.get(column).map_or_else(
                || "-".to_owned(),
                |value| match value {
                    Value::Text(text) => text.chars().take(80).collect(),
                    other => format!("{other:?}"),
                },
            );
            format!("{column}={value}")
        })
        .collect();
    shown.join(" ")
}

/// Check each destination table holds exactly what was written to it.
async fn finish(copier: &mut Copier<'_>, tables: &[TableReport]) -> Result<(), MigrateError> {
    let mut mismatches: Vec<String> = Vec::new();
    for report in tables {
        if !matches!(report.outcome, "copied" | "broadcast" | "destination-only") {
            continue;
        }
        for destination in &mut copier.destinations {
            let expected = report
                .per_tenant
                .get(destination.tenant.as_str())
                .copied()
                .unwrap_or(0);
            let rows = destination
                .tx()?
                .query(
                    format!("SELECT COUNT(*) FROM {}", quote(&report.table)),
                    Vec::new(),
                )
                .await?;
            let actual = rows
                .first()
                .map(|row| row.i64(0))
                .transpose()?
                .unwrap_or(-1);
            if i64::try_from(expected).ok() != Some(actual) {
                mismatches.push(format!(
                    "{} in {}: wrote {expected}, holds {actual}",
                    report.table,
                    destination.tenant.as_str()
                ));
            }
        }
        let written: u64 = report.per_tenant.values().sum();
        let expected_total = if report.outcome == "broadcast" {
            report.source_rows * copier.map.len() as u64
        } else {
            report.source_rows
        };
        if written != expected_total {
            mismatches.push(format!(
                "{}: control.db has {} rows, {written} were written",
                report.table, report.source_rows
            ));
        }
    }
    if mismatches.is_empty() {
        Ok(())
    } else {
        Err(MigrateError::CountMismatch(mismatches.join("; ")))
    }
}

/// The destination's triggers admit an ingress owner decision only in steps:
/// the message is inserted undecided, a rejection needs its source at `0`,
/// and the final `1` or `2` follows once the rejections exist. So `0` is set
/// right after the messages, the final decision right after the rejections.
async fn apply_owner_decisions(copier: &mut Copier<'_>, table: &str) -> Result<(), MigrateError> {
    let undecided = match table {
        "ingress_messages" => true,
        "ingress_owner_rejections" => false,
        _ => return Ok(()),
    };
    for (tenant, decisions) in copier.decisions.iter().enumerate() {
        for (key, decision) in decisions {
            let step = if undecided { 0 } else { *decision };
            if !undecided && step == 0 {
                continue;
            }
            copier.destinations[tenant]
                .tx()?
                .execute(
                    "UPDATE ingress_messages SET owner_decision = ?1 WHERE message_key = ?2",
                    vec![Value::Integer(step), Value::Text(key.clone())],
                )
                .await?;
        }
    }
    Ok(())
}
