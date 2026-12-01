//! The migration runner over the deployment catalog: the initial v1 schema
//! (version 1) and the versions after it.

use super::{
    sql, Migration, MigrationRunner, INITIAL_SCHEMA_VERSION, TENANT_SCOPED_CHANNELS_VERSION,
    TENANT_SCOPED_EXTENSIONS_VERSION, TENANT_SCOPED_TUPLES_VERSION,
};
use crate::db::{
    migration_checksum, Database, DatabaseConfig, DatabaseDriver, DatabaseError,
    MigrationLedgerError,
};
use crate::ingress::test_support::{runbook_sql_block, runbook_statements};
use sqlx::{Column, Row};
use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;

type LedgerRow = (i64, String, Option<String>);

fn initial_row() -> LedgerRow {
    let initial = MigrationRunner::single()
        .migrations
        .into_iter()
        .find(|migration| migration.version == INITIAL_SCHEMA_VERSION)
        .expect("the catalog starts with v1");
    let checksum = migration_checksum(&initial);
    (INITIAL_SCHEMA_VERSION, initial.description, Some(checksum))
}

/// Every catalog entry as a run that applies it records it.
fn catalog_rows() -> Vec<LedgerRow> {
    MigrationRunner::single()
        .migrations
        .iter()
        .map(|migration| {
            (
                migration.version,
                migration.description.clone(),
                Some(migration_checksum(migration)),
            )
        })
        .collect()
}

/// The catalog's versions, in order.
fn catalog_versions() -> Vec<i64> {
    MigrationRunner::single()
        .migrations
        .iter()
        .map(|migration| migration.version)
        .collect()
}

async fn ledger(db: &Database) -> Vec<LedgerRow> {
    let conn = db.guard().await.expect("database guard");
    let mut rows = conn
        .query(
            "SELECT version, description, checksum FROM _migrations ORDER BY version",
            (),
        )
        .await
        .expect("read the ledger");
    let mut ledger = Vec::new();
    while let Some(row) = rows.next().await.expect("ledger row") {
        ledger.push((
            row.get(0).expect("version"),
            row.get(1).expect("description"),
            row.get(2).expect("checksum"),
        ));
    }
    ledger
}

async fn replace_ledger(db: &Database, rows: &[(i64, String, String)]) {
    let conn = db.guard().await.expect("database guard");
    conn.execute("DELETE FROM _migrations", ())
        .await
        .expect("clear the ledger");
    for (version, description, checksum) in rows {
        conn.execute(
            "INSERT INTO _migrations (version, description, checksum) VALUES (?, ?, ?)",
            crate::db_params![*version, description.as_str(), checksum.as_str()],
        )
        .await
        .expect("seed a ledger row");
    }
}

#[tokio::test]
async fn a_fresh_sqlite_database_is_built_from_v1() {
    let db = Database::in_memory("v1-fresh").await.expect("sqlite");
    let applied = MigrationRunner::single().run(&db).await.expect("migrate");
    assert_eq!(
        applied,
        vec![
            INITIAL_SCHEMA_VERSION,
            TENANT_SCOPED_CHANNELS_VERSION,
            TENANT_SCOPED_TUPLES_VERSION,
            TENANT_SCOPED_EXTENSIONS_VERSION
        ]
    );
    assert_eq!(applied, catalog_versions());
    assert_eq!(ledger(&db).await, catalog_rows());
    assert_eq!(
        ledger(&db).await.first(),
        Some(&initial_row())
    );
    let conn = db.guard().await.expect("guard");
    for table in [
        "users",
        "channels",
        "ingress_protocol_epoch",
        "sm_durable_sessions",
        "tenant_placement_leases",
        "xmpp_oauth_grants",
        "entity_caps",
    ] {
        let mut rows = conn
            .query(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?",
                crate::db_params![table],
            )
            .await
            .expect("look the table up");
        let found: i64 = rows
            .next()
            .await
            .expect("row")
            .expect("row")
            .get(0)
            .expect("count");
        assert_eq!(found, 1, "v1 creates {table}");
    }
    let mut rows = conn
        .query("SELECT id, epoch FROM ingress_protocol_epoch", ())
        .await
        .expect("read the epoch");
    let row = rows
        .next()
        .await
        .expect("row")
        .expect("the static epoch row");
    assert_eq!(
        (row.get::<i64>(0).unwrap(), row.get::<i64>(1).unwrap()),
        (1, 0)
    );
}

#[tokio::test]
async fn an_unrecorded_schema_is_refused_before_v1_runs() {
    let db = Database::in_memory("v1-unrecorded").await.expect("sqlite");
    db.guard()
        .await
        .expect("guard")
        .execute("CREATE TABLE users (id TEXT PRIMARY KEY)", ())
        .await
        .expect("create a table the runner did not record");
    let error = MigrationRunner::single()
        .run(&db)
        .await
        .expect_err("unrecorded");
    assert!(matches!(
        error,
        DatabaseError::MigrationLedger(MigrationLedgerError::SchemaWithoutLedger { ref table })
            if table == "users"
    ));
    // The refusal rolls back the transaction that created the ledger, so
    // the table the test created is the only one left.
    let conn = db.guard().await.expect("guard");
    let mut rows = conn
        .query(
            "SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name",
            (),
        )
        .await
        .expect("list tables");
    let mut tables = Vec::new();
    while let Some(row) = rows.next().await.expect("table row") {
        tables.push(row.get::<String>(0).expect("table name"));
    }
    assert_eq!(tables, vec!["users".to_string()]);
}

#[tokio::test]
async fn a_ledger_version_this_binary_does_not_know_is_refused() {
    let db = Database::in_memory("v1-unknown").await.expect("sqlite");
    MigrationRunner::single().run(&db).await.expect("migrate");
    let newer = MigrationRunner::single()
        .latest_version()
        .expect("a catalog")
        + 1;
    db.guard()
        .await
        .expect("guard")
        .execute(
            "INSERT INTO _migrations (version, description, checksum) VALUES (?, ?, ?)",
            crate::db_params![newer, "from a newer release", "0".repeat(64)],
        )
        .await
        .expect("record a newer migration");
    let error = MigrationRunner::single().run(&db).await.expect_err("newer");
    assert!(matches!(
        error,
        DatabaseError::MigrationLedger(MigrationLedgerError::UnknownVersion { version, .. })
            if version == newer
    ));
}

#[tokio::test]
async fn single_runner_is_idempotent_with_a_stable_ledger() {
    let db = Database::in_memory("idempotent-migration-ledger")
        .await
        .unwrap();
    let runner = MigrationRunner::single();
    let first = runner.run(&db).await.unwrap();
    let count = migration_ledger_row_count(&db).await;
    assert!(!first.is_empty());
    assert!(runner.run(&db).await.unwrap().is_empty());
    assert_eq!(migration_ledger_row_count(&db).await, count);
}

/// Runs without PostgreSQL: the extractor must accept the checked-in
/// ConfigMap exactly as formatted, so a parser/format drift fails here and
/// not only in the Postgres lane.
#[test]
fn ingress_monitoring_configmap_extracts_every_query() {
    let yaml_path = monitoring_configmap_path();
    let yaml = fs::read_to_string(&yaml_path).unwrap_or_else(|error| {
        panic!(
            "read ingress monitoring ConfigMap at {} (is the flake.nix postUnpack copy intact?): {error}",
            yaml_path.display()
        )
    });
    let queries = extract_monitoring_queries(&yaml).expect("extract ingress monitoring queries");
    let names: Vec<&str> = queries.iter().map(|query| query.name.as_str()).collect();
    assert_eq!(names, EXPECTED_MONITORING_QUERIES);
    for query in &queries {
        assert!(
            !query.metrics.is_empty() && query.sql.contains("FROM"),
            "query {} extracted without metrics or SQL",
            query.name
        );
    }
}

#[test]
fn ingress_monitoring_kind_families_match_storage_codes() {
    let yaml = fs::read_to_string(monitoring_configmap_path()).expect("read monitoring ConfigMap");
    let queries = extract_monitoring_queries(&yaml).expect("extract monitoring queries");
    let query = queries
        .iter()
        .find(|query| query.name == "waddle_ingress_nonterminal")
        .expect("non-terminal monitoring query");
    let arms: Vec<(i32, &str)> = query
        .sql
        .lines()
        .filter_map(|line| line.trim().strip_prefix("WHEN "))
        .map(|arm| {
            let (code, name) = arm.split_once(" THEN ").expect("CASE arm shape");
            (
                code.parse().expect("integer storage code"),
                name.strip_prefix('\'')
                    .and_then(|name| name.strip_suffix('\''))
                    .expect("quoted storage family"),
            )
        })
        .collect();
    assert_eq!(
        arms,
        waddle_xmpp::ingress::IngressEffectIntent::storage_kind_names(),
        "monitoring CASE must cover exactly the stable storage-code families"
    );
}

const EXPECTED_MONITORING_QUERIES: [&str; 10] = [
    "waddle_ingress_table",
    "waddle_ingress_gc",
    "waddle_ingress_messages",
    "waddle_ingress_cohort",
    "waddle_ingress_streams",
    "waddle_ingress_nonterminal",
    "waddle_ingress_nonterminal_age",
    "waddle_ingress_room_requests",
    "waddle_ingress_direct_requests",
    "waddle_ingress_mailbox_dead_letters",
];

fn monitoring_configmap_path() -> PathBuf {
    PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("test runner sets CARGO_MANIFEST_DIR")).join(
        "../../../infrastructure/waddle.cloud/gitops/waddle-server/postgresql-monitoring-ingress.yaml",
    )
}

#[derive(Debug)]
struct MonitoringQuery {
    name: String,
    sql: String,
    metrics: Vec<String>,
}

/// Extract the fixed CNPG ConfigMap shape without a YAML dependency.
///
/// The `queries` literal must use four-space query names, an exact six-space
/// `query: |` field whose SQL is indented eight spaces, and an exact
/// six-space `metrics:` field whose metric maps begin with eight-space
/// `- <column>:` entries. Formatting that changes those anchors is rejected
/// so no query can be silently omitted from schema-drift coverage.
fn extract_monitoring_queries(yaml: &str) -> Result<Vec<MonitoringQuery>, String> {
    let lines: Vec<&str> = yaml.lines().collect();
    let queries_start = lines
        .iter()
        .position(|line| *line == "  queries: |")
        .ok_or("missing exact ConfigMap `  queries: |` block")?;
    let query_end = lines[queries_start + 1..]
        .iter()
        .position(|line| !line.is_empty() && !line.starts_with(' '))
        .map_or(lines.len(), |offset| queries_start + 1 + offset);

    let mut headers = Vec::new();
    for (index, &line) in lines
        .iter()
        .enumerate()
        .take(query_end)
        .skip(queries_start + 1)
    {
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        if line.starts_with('\t') {
            return Err(format!("line {} uses tab indentation", index + 1));
        }
        if indentation(line) == 4 {
            let name = line
                .strip_prefix("    ")
                .and_then(|value| value.strip_suffix(':'))
                .filter(|value| !value.is_empty() && !value.contains(char::is_whitespace))
                .ok_or_else(|| format!("line {} is not a four-space query name", index + 1))?;
            headers.push((index, name));
        }
    }
    if headers.is_empty() {
        return Err("ConfigMap queries block contains no four-space query names".to_string());
    }
    if let Some((first_header, _)) = headers.first() {
        for (offset, line) in lines[queries_start + 1..*first_header].iter().enumerate() {
            if !line.trim().is_empty() && !line.trim_start().starts_with('#') {
                return Err(format!(
                    "queries block has content before its first query name at line {}",
                    queries_start + 2 + offset
                ));
            }
        }
    }

    headers
        .iter()
        .enumerate()
        .map(|(header_index, &(start, name))| {
            let end = headers
                .get(header_index + 1)
                .map_or(query_end, |(next, _)| *next);
            extract_query_block(&lines, start, end, name)
        })
        .collect()
}

fn extract_query_block(
    lines: &[&str],
    start: usize,
    end: usize,
    name: &str,
) -> Result<MonitoringQuery, String> {
    let query_fields: Vec<usize> = (start + 1..end)
        .filter(|&index| lines[index] == "      query: |")
        .collect();
    let metrics_fields: Vec<usize> = (start + 1..end)
        .filter(|&index| lines[index] == "      metrics:")
        .collect();
    if query_fields.len() != 1 || metrics_fields.len() != 1 {
        return Err(format!(
            "query {name} must contain exactly one `      query: |` and one `      metrics:` field"
        ));
    }

    let query_start = query_fields[0];
    let metrics_start = metrics_fields[0];
    if metrics_start <= query_start {
        return Err(format!("query {name} places metrics before its SQL"));
    }
    for (offset, line) in lines[start + 1..query_start].iter().enumerate() {
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        if !line.starts_with("      ") || line.starts_with("        ") {
            return Err(format!(
                "query {name} has malformed field indentation before SQL at line {}",
                start + 2 + offset
            ));
        }
    }
    let sql_end = (query_start + 1..end)
        .find(|&index| lines[index].starts_with("      ") && !lines[index].starts_with("        "))
        .unwrap_or(end);
    if sql_end > metrics_start {
        return Err(format!("query {name} has no field after its SQL literal"));
    }

    let mut sql = Vec::new();
    for (offset, line) in lines[query_start + 1..sql_end].iter().enumerate() {
        if line.is_empty() {
            sql.push(String::new());
        } else if let Some(sql_line) = line.strip_prefix("        ") {
            sql.push(sql_line.to_string());
        } else {
            return Err(format!(
                "query {name} has non-eight-space SQL indentation at line {}",
                query_start + 2 + offset
            ));
        }
    }
    if sql.iter().all(|line| line.trim().is_empty()) {
        return Err(format!("query {name} has an empty SQL literal"));
    }
    for (offset, line) in lines[sql_end..metrics_start].iter().enumerate() {
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        if !line.starts_with("      ") || line.starts_with("        ") {
            return Err(format!(
                "query {name} has malformed field indentation before metrics at line {}",
                sql_end + 1 + offset
            ));
        }
    }

    let mut metrics = Vec::new();
    for (offset, line) in lines[metrics_start + 1..end].iter().enumerate() {
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        if let Some(metric) = line.strip_prefix("        - ") {
            let metric = metric
                .strip_suffix(':')
                .filter(|metric| !metric.is_empty() && !metric.contains(char::is_whitespace))
                .ok_or_else(|| {
                    format!(
                        "query {name} has malformed metric entry at line {}",
                        metrics_start + 2 + offset
                    )
                })?;
            if !metrics.iter().all(|existing| existing != metric) {
                return Err(format!(
                    "query {name} declares metric {metric} more than once"
                ));
            }
            metrics.push(metric.to_string());
        } else if line.starts_with("            ") && !metrics.is_empty() {
            continue;
        } else {
            return Err(format!(
                "query {name} has malformed metrics indentation at line {}",
                metrics_start + 2 + offset
            ));
        }
    }
    if metrics.is_empty() {
        return Err(format!("query {name} declares no metric columns"));
    }

    Ok(MonitoringQuery {
        name: name.to_string(),
        sql: sql.join("\n"),
        metrics,
    })
}

fn indentation(line: &str) -> usize {
    line.len() - line.trim_start_matches(' ').len()
}

async fn migration_ledger_row_count(db: &Database) -> i64 {
    let conn = db.guard().await.expect("database guard");
    let mut rows = conn
        .query("SELECT COUNT(*) FROM _migrations", ())
        .await
        .expect("query migration ledger count");
    let row = rows
        .next()
        .await
        .expect("read migration ledger count")
        .expect("migration ledger count row");
    row.get(0).expect("decode migration ledger count")
}

async fn migration_ledger_checksum(db: &Database, version: i64) -> Option<String> {
    let conn = db.guard().await.expect("database guard");
    let mut rows = conn
        .query(
            "SELECT checksum FROM _migrations WHERE version = ?",
            crate::db_params![version],
        )
        .await
        .expect("query migration ledger checksum");
    let row = rows
        .next()
        .await
        .expect("read migration ledger checksum")
        .expect("migration ledger checksum row");
    row.get(0).expect("decode migration ledger checksum")
}

async fn assert_nonterminal_monitoring_index(db: &Database) {
    let (query, expected_suffix) = match db.driver() {
        DatabaseDriver::Sqlite => (
            "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = 'ingress_messages_nonterminal_created_at_idx'",
            "(created_at) WHERE terminal_at IS NULL",
        ),
    };
    let conn = db.guard().await.expect("index catalog connection");
    let mut rows = conn
        .query(query, ())
        .await
        .expect("query non-terminal index");
    let definition: String = rows
        .next()
        .await
        .expect("index catalog result")
        .expect("non-terminal index exists")
        .get(0)
        .expect("index definition");
    assert!(
        definition.ends_with(expected_suffix),
        "index definition: {definition}"
    );
}

const OBSERVER_TABLES: [&str; 6] = [
    "extension_room_observers",
    "extension_room_sources",
    "extension_room_source_revisions",
    "extension_room_observation_work",
    "extension_room_observation_receipts",
    "extension_room_publications",
];
