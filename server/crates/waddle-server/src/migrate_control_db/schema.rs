//! The tenant baseline schema as the migration needs it: the columns of each
//! table and the order tables can be inserted in.

use std::collections::{BTreeMap, BTreeSet};

use waddle_tenancy::tenant_schema::TENANT_BASELINE_SQL;

use super::catalog::{TableSpec, Treatment, CATALOG};
use super::error::MigrateError;

async fn strings(
    conn: &turso::Connection,
    sql: &str,
    column: usize,
) -> Result<Vec<String>, MigrateError> {
    let mut rows = conn.query(sql, ()).await?;
    let mut out = Vec::new();
    while let Some(row) = rows.next().await? {
        if let turso::Value::Text(value) = row.get_value(column)? {
            out.push(value);
        }
    }
    Ok(out)
}

/// Columns and foreign keys of the baseline schema.
#[derive(Debug, Clone, Default)]
pub struct BaselineSchema {
    columns: BTreeMap<String, Vec<String>>,
    parents: BTreeMap<String, BTreeSet<String>>,
}

impl BaselineSchema {
    /// Build the baseline in a scratch in-memory database and read it back.
    pub async fn load() -> Result<Self, MigrateError> {
        let db = turso::Builder::new_local(":memory:").build().await?;
        let conn = db.connect()?;
        conn.execute_batch(TENANT_BASELINE_SQL).await?;
        let tables = strings(
            &conn,
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' AND substr(name, 1, 8) <> '__turso_'",
            0,
        )
        .await?;
        let mut schema = Self::default();
        for table in tables {
            let columns = strings(&conn, &format!("PRAGMA table_info(\"{table}\")"), 1).await?;
            let parents =
                strings(&conn, &format!("PRAGMA foreign_key_list(\"{table}\")"), 2).await?;
            schema.columns.insert(table.clone(), columns);
            schema.parents.insert(table, parents.into_iter().collect());
        }
        Ok(schema)
    }

    pub fn tables(&self) -> impl Iterator<Item = &str> {
        self.columns.keys().map(String::as_str)
    }

    pub fn columns_of(&self, table: &str) -> Option<&[String]> {
        self.columns.get(table).map(Vec::as_slice)
    }

    /// The destination tables (copied, broadcast or empty) in an order that inserts
    /// every table after the tables its foreign keys and `after` name.
    pub fn insertion_order(&self) -> Result<Vec<&'static TableSpec>, MigrateError> {
        let copied: Vec<&'static TableSpec> = CATALOG
            .iter()
            .filter(|spec| !matches!(spec.treatment, Treatment::Dropped(_)))
            .collect();
        let names: BTreeSet<&str> = copied.iter().map(|spec| spec.name).collect();
        let mut placed: BTreeSet<&str> = BTreeSet::new();
        let mut order = Vec::with_capacity(copied.len());
        while order.len() < copied.len() {
            let before = order.len();
            for spec in &copied {
                if placed.contains(spec.name) {
                    continue;
                }
                let foreign = self
                    .parents
                    .get(spec.name)
                    .into_iter()
                    .flatten()
                    .map(String::as_str);
                let blocked = foreign.chain(spec.after.iter().copied()).any(|parent| {
                    parent != spec.name && names.contains(parent) && !placed.contains(parent)
                });
                if !blocked {
                    placed.insert(spec.name);
                    order.push(*spec);
                }
            }
            if order.len() == before {
                let stuck: Vec<&str> = copied
                    .iter()
                    .map(|spec| spec.name)
                    .filter(|name| !placed.contains(name))
                    .collect();
                return Err(MigrateError::Internal(format!(
                    "foreign keys form a cycle among {stuck:?}"
                )));
            }
        }
        Ok(order)
    }
}
