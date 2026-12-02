//! The tenant baseline schema as the migration needs it: the columns of each
//! table and the order tables can be inserted in.

use std::collections::{BTreeMap, BTreeSet};

use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{ConnectOptions, Row};
use waddle_tenancy::tenant_schema::TENANT_BASELINE_SQL;

use super::catalog::{TableSpec, Treatment, CATALOG};
use super::error::MigrateError;

/// Columns and foreign keys of the baseline schema.
#[derive(Debug, Clone, Default)]
pub struct BaselineSchema {
    columns: BTreeMap<String, Vec<String>>,
    parents: BTreeMap<String, BTreeSet<String>>,
}

impl BaselineSchema {
    /// Build the baseline in a scratch in-memory database and read it back.
    pub async fn load() -> Result<Self, MigrateError> {
        let mut conn = SqliteConnectOptions::new()
            .in_memory(true)
            .connect()
            .await?;
        sqlx::raw_sql(TENANT_BASELINE_SQL)
            .execute(&mut conn)
            .await?;
        let tables: Vec<String> = sqlx::query(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
        )
        .fetch_all(&mut conn)
        .await?
        .iter()
        .map(|row| row.get::<String, _>(0))
        .collect();
        let mut schema = Self::default();
        for table in tables {
            let columns = sqlx::query(&format!("PRAGMA table_info(\"{table}\")"))
                .fetch_all(&mut conn)
                .await?
                .iter()
                .map(|row| row.get::<String, _>("name"))
                .collect();
            let parents = sqlx::query(&format!("PRAGMA foreign_key_list(\"{table}\")"))
                .fetch_all(&mut conn)
                .await?
                .iter()
                .map(|row| row.get::<String, _>("table"))
                .collect();
            schema.columns.insert(table.clone(), columns);
            schema.parents.insert(table, parents);
        }
        Ok(schema)
    }

    pub fn tables(&self) -> impl Iterator<Item = &str> {
        self.columns.keys().map(String::as_str)
    }

    pub fn columns_of(&self, table: &str) -> Option<&[String]> {
        self.columns.get(table).map(Vec::as_slice)
    }

    /// The copied tables (`Copy` and `Broadcast`) in an order that inserts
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
