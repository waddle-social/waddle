//! The tenant files the rows are written into.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use waddle_broker_core::identity::TenantId;
use waddle_tenancy::tenant_db::{
    build_template, provision_from_template, TenantDb, TenantDbOptions, TenantTxHandle, TxMode,
};
use waddle_tenancy::tenant_schema::{TENANT_BASELINE_SQL, TENANT_SCHEMA_VERSION};

use super::catalog::{TableSpec, Treatment};
use super::error::MigrateError;
use crate::config::LineageConfig;
use crate::db::lineage::{self, LineageUuid};
use crate::db::Database;

/// An idle gap between statements of the one long transaction per tenant is
/// normal here: the other tenants' tables are being copied meanwhile.
const TX_IDLE: Duration = Duration::from_secs(24 * 60 * 60);

fn options() -> TenantDbOptions {
    TenantDbOptions::default()
        .with_expected_schema_version(TENANT_SCHEMA_VERSION)
        .with_tx_idle_timeout(TX_IDLE)
        .with_tx_gap_warn(TX_IDLE)
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_owned();
    os.push(suffix);
    PathBuf::from(os)
}

/// `<data_dir>/<tenant>.db`, where the server looks for it.
pub fn tenant_path(data_dir: &Path, tenant: &TenantId) -> PathBuf {
    data_dir.join(format!("{}.db", tenant.as_str()))
}

fn quote(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

/// The processes that hold `path` open, found through `/proc`. A tenant file
/// cannot be probed by opening it (a second owner would corrupt a server's
/// view of it), so the check only looks. Processes of other users and other
/// mount namespaces are not visible: run the migration where the server ran.
#[cfg(target_os = "linux")]
fn open_by(path: &Path) -> Vec<u32> {
    let Ok(target) = std::fs::canonicalize(path) else {
        return Vec::new();
    };
    let Ok(processes) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut holders = Vec::new();
    for process in processes.filter_map(Result::ok) {
        let Some(pid) = process
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(descriptors) = std::fs::read_dir(process.path().join("fd")) else {
            continue;
        };
        let holds = descriptors
            .filter_map(Result::ok)
            .filter_map(|fd| std::fs::read_link(fd.path()).ok())
            .any(|link| link == target);
        if holds {
            holders.push(pid);
        }
    }
    holders
}

#[cfg(not(target_os = "linux"))]
fn open_by(_path: &Path) -> Vec<u32> {
    Vec::new()
}

/// One tenant's file with its open write transaction.
pub struct Destination {
    pub tenant: TenantId,
    path: PathBuf,
    created: bool,
    db: TenantDb,
    tx: Option<TenantTxHandle>,
    /// The lineage this file was enrolled under.
    pub lineage: LineageUuid,
}

impl Destination {
    pub fn tx(&mut self) -> Result<&mut TenantTxHandle, MigrateError> {
        self.tx
            .as_mut()
            .ok_or_else(|| MigrateError::Internal("transaction already finished".to_owned()))
    }
}

/// Which copied tables of an existing tenant file already hold rows.
async fn tables_with_rows(
    db: &TenantDb,
    copied: &[&'static TableSpec],
) -> Result<Vec<&'static str>, MigrateError> {
    let mut found = Vec::new();
    for spec in copied {
        let rows = db
            .query(
                format!("SELECT 1 FROM {} LIMIT 1", quote(spec.name)),
                Vec::new(),
            )
            .await?;
        if !rows.is_empty() {
            found.push(spec.name);
        }
    }
    Ok(found)
}

/// Whether `db` is a file of the retired `TursoTenantStore` (it carries its
/// `tenant_placement_fence` table), and which of its tables hold rows.
///
/// Such a file sits where the per-tenant database goes but has another
/// schema, so it can be neither probed with the baseline's table names nor
/// opened as a baseline.
async fn legacy_store_rows(db: &TenantDb) -> Result<Option<Vec<String>>, MigrateError> {
    let names = db
        .query(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'"
                .to_owned(),
            Vec::new(),
        )
        .await?;
    let names = names
        .iter()
        .map(|row| row.text(0).map(str::to_owned))
        .collect::<Result<Vec<String>, _>>()?;
    if !names.iter().any(|name| name == "tenant_placement_fence") {
        return Ok(None);
    }
    let mut holding = Vec::new();
    for name in &names {
        let rows = db
            .query(format!("SELECT 1 FROM {} LIMIT 1", quote(name)), Vec::new())
            .await?;
        if !rows.is_empty() {
            holding.push(name.clone());
        }
    }
    Ok(Some(holding))
}

/// Open every tenant's file, creating the missing ones from the baseline
/// template, and begin one write transaction on each.
///
/// A file that already holds rows of the copied tables is refused. With
/// `force`, it is moved aside under a `.replaced-<time>` name instead and a
/// fresh file takes its place; nothing is deleted. Opening a file a running
/// server owns fails, which refuses the run.
pub async fn prepare(
    data_dir: &Path,
    tenants: &[TenantId],
    copied: &[&'static TableSpec],
    force: bool,
    lineage: &LineageConfig,
) -> Result<Vec<Destination>, MigrateError> {
    tokio::fs::create_dir_all(data_dir)
        .await
        .map_err(|error| MigrateError::io(data_dir, error))?;
    let probed: Vec<&'static TableSpec> = copied
        .iter()
        .copied()
        .filter(|spec| {
            matches!(
                spec.treatment,
                Treatment::Copy(_) | Treatment::Broadcast | Treatment::DestinationOnly
            )
        })
        .collect();
    // Look at every existing file before touching any of them.
    let mut occupied: Vec<(PathBuf, Vec<&'static str>)> = Vec::new();
    let mut legacy_empty: Vec<PathBuf> = Vec::new();
    for tenant in tenants {
        let path = tenant_path(data_dir, tenant);
        if !path.exists() {
            continue;
        }
        let holders = open_by(&path);
        if !holders.is_empty() {
            return Err(MigrateError::Refused(format!(
                "{} is open in process(es) {holders:?}: stop the server that serves it and \
                 run again",
                path.display()
            )));
        }
        // A retired-store file carries no schema version, so it is classified
        // through an unversioned open before the baseline's version is required.
        let unversioned = TenantDb::open(&path, TenantDbOptions::default())
            .await
            .map_err(|error| {
                MigrateError::Refused(format!(
                    "{} cannot be opened ({error}); stop the server that serves it and run again",
                    path.display()
                ))
            })?;
        let legacy = legacy_store_rows(&unversioned).await;
        unversioned.close().await?;
        let db = if matches!(legacy, Ok(Some(_))) {
            None
        } else {
            Some(TenantDb::open(&path, options()).await.map_err(|error| {
                MigrateError::Refused(format!(
                    "{} cannot be opened ({error}); stop the server that serves it and run again",
                    path.display()
                ))
            })?)
        };
        let tables = match &db {
            Some(db) => {
                let tables = tables_with_rows(db, &probed).await;
                db.clone().close().await?;
                tables
            }
            None => Ok(Vec::new()),
        };
        match legacy? {
            Some(holding) if !holding.is_empty() => {
                return Err(MigrateError::Refused(format!(
                    "{} is a file of the retired per-tenant store and holds rows in {}; \
                     migrate it by hand",
                    path.display(),
                    holding.join(", ")
                )));
            }
            Some(_) => legacy_empty.push(path),
            None => {
                let tables = tables?;
                if !tables.is_empty() {
                    occupied.push((path, tables));
                }
            }
        }
    }
    if !occupied.is_empty() && !force {
        let listing = occupied
            .iter()
            .map(|(path, tables)| {
                format!(
                    "{} holds rows in {}",
                    path.display(),
                    tables
                        .iter()
                        .take(5)
                        .copied()
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            })
            .collect::<Vec<_>>()
            .join("; ");
        return Err(MigrateError::Refused(format!(
            "destination already holds data ({listing}); a tenant file that takes writes is \
             newer than control.db. Use --force-empty-check to move it aside and start from \
             a fresh file"
        )));
    }
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let displaced = occupied
        .iter()
        .map(|(path, _)| path)
        .chain(legacy_empty.iter());
    for path in displaced {
        let aside = sidecar(path, &format!(".replaced-{stamp}"));
        tokio::fs::rename(path, &aside)
            .await
            .map_err(|error| MigrateError::io(path, error))?;
        for suffix in ["-wal", "-shm"] {
            let _ = tokio::fs::remove_file(sidecar(path, suffix)).await;
        }
    }
    let template = data_dir.join("template.db");
    let mut opened: Vec<Destination> = Vec::new();
    for tenant in tenants {
        match open_one(data_dir, &template, tenant, lineage).await {
            Ok(destination) => opened.push(destination),
            Err(error) => {
                abandon(opened).await;
                return Err(error);
            }
        }
    }
    Ok(opened)
}

async fn open_one(
    data_dir: &Path,
    template: &Path,
    tenant: &TenantId,
    lineage: &LineageConfig,
) -> Result<Destination, MigrateError> {
    let path = tenant_path(data_dir, tenant);
    let created = !path.exists();
    if created {
        if !template.exists() {
            build_template(template, TENANT_BASELINE_SQL, TENANT_SCHEMA_VERSION).await?;
        }
        provision_from_template(template, &path).await?;
    }
    let db = TenantDb::open(&path, options()).await?;
    // The lineage API opens its own transactions, so the file is enrolled
    // before the long copy transaction begins. A file enrolled but never
    // copied into holds no data (the occupied check looks at data tables
    // only); a later run enrolls it again idempotently.
    let enrolled = {
        let database = Database::from_tenant_db(tenant.as_str(), db.clone());
        match lineage::ensure_table(&database).await {
            Ok(()) => lineage::enroll(&database, lineage).await,
            Err(error) => Err(error),
        }
    };
    let lineage_uuid = match enrolled {
        Ok(attested) => attested.lineage_uuid,
        Err(error) => {
            let _ = db.close().await;
            if created {
                remove_files(&path);
            }
            return Err(MigrateError::Refused(format!(
                "enrolling lineage of {tenant}: {error}"
            )));
        }
    };
    let tx = match db.begin(TxMode::Write).await {
        Ok(tx) => tx,
        Err(error) => {
            let _ = db.close().await;
            if created {
                remove_files(&path);
            }
            return Err(error.into());
        }
    };
    Ok(Destination {
        tenant: tenant.clone(),
        path,
        created,
        db,
        tx: Some(tx),
        lineage: lineage_uuid,
    })
}

fn remove_files(path: &Path) {
    let _ = std::fs::remove_file(path);
    for suffix in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(sidecar(path, suffix));
    }
}

/// Roll every transaction back and remove the files this run created.
pub async fn abandon(destinations: Vec<Destination>) {
    for destination in destinations {
        let Destination {
            path,
            created,
            db,
            tx,
            ..
        } = destination;
        if let Some(tx) = tx {
            let _ = tx.rollback().await;
        }
        let _ = db.close().await;
        if created {
            remove_files(&path);
        }
    }
}

/// Commit every tenant's transaction in turn, then close the files so each
/// is a complete database. When a commit fails, the tenants committed before
/// it keep their rows; the error says which.
pub async fn commit(destinations: Vec<Destination>) -> Result<(), MigrateError> {
    let mut committed: Vec<String> = Vec::new();
    let mut remaining = destinations.into_iter();
    while let Some(mut destination) = remaining.next() {
        let name = destination.tenant.as_str().to_owned();
        let outcome = match destination.tx.take() {
            Some(tx) => tx.commit().await,
            None => Ok(()),
        };
        if let Err(error) = outcome {
            let rest: Vec<Destination> = std::iter::once(destination).chain(remaining).collect();
            abandon(rest).await;
            return Err(MigrateError::Internal(format!(
                "committing {name} failed ({error}); committed before it: [{}]. Those files \
                 are complete and the others were rolled back: run again with \
                 --force-empty-check",
                committed.join(", ")
            )));
        }
        destination.db.close().await?;
        committed.push(name);
    }
    Ok(())
}

/// Reopen every committed tenant file and run the server's tenant lineage
/// verification against it, as startup does. A file that fails, or that
/// attests a different lineage than the one enrolled, fails the run.
pub async fn verify_enrolled(
    data_dir: &Path,
    enrolled: &[(TenantId, LineageUuid)],
    lineage: &LineageConfig,
) -> Result<(), MigrateError> {
    for (tenant, expected) in enrolled {
        let path = tenant_path(data_dir, tenant);
        let db = TenantDb::open(&path, options()).await?;
        let outcome = {
            let database = Database::from_tenant_db(tenant.as_str(), db.clone());
            lineage::verify_tenant(&database, lineage).await
        };
        let _ = db.close().await;
        match outcome {
            Ok(attested) if attested.lineage_uuid == *expected => {}
            Ok(attested) => {
                return Err(MigrateError::Internal(format!(
                    "{tenant} attests lineage {} but was enrolled as {expected}",
                    attested.lineage_uuid
                )));
            }
            Err(error) => {
                return Err(MigrateError::Internal(format!(
                    "{} failed tenant lineage verification after migration: {error}",
                    path.display()
                )));
            }
        }
    }
    Ok(())
}
