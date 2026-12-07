//! Template-based provisioning: the baseline schema is applied once into a
//! template file, and each tenant is a file copy of it. Opening a tenant then
//! checks `schema_version` and only runs DDL to migrate an older file forward
//! (see [`crate::tenant_schema::TENANT_MIGRATIONS`]).

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::tenant_db::error::TenantDbError;
use crate::tenant_db::handle::TenantDb;
use crate::tenant_db::options::TenantDbOptions;
use crate::tenant_db::value::Value;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_owned();
    os.push(suffix);
    PathBuf::from(os)
}

/// Build a template database file at `path` from `schema_sql` (`;`-separated
/// DDL) and stamp `schema_version` with `version`. The result is a single
/// checkpointed file with no WAL. Fails if `path` already exists.
pub async fn build_template(
    path: impl AsRef<Path>,
    schema_sql: &str,
    version: i64,
) -> Result<(), TenantDbError> {
    let path = path.as_ref().to_path_buf();
    if tokio::fs::metadata(&path).await.is_ok() {
        return Err(TenantDbError::io(
            format!("template {} already exists", path.display()),
            std::io::Error::from(ErrorKind::AlreadyExists),
        ));
    }
    let building = with_suffix(&path, ".building");
    cleanup(&building);
    let result = build_into(&building, schema_sql, version).await;
    if let Err(e) = result {
        cleanup(&building);
        return Err(e);
    }
    let finish = {
        let building = building.clone();
        let path = path.clone();
        move || -> Result<(), TenantDbError> {
            // After a TRUNCATE checkpoint the WAL must be empty; a copied main
            // file alone is only a complete database in that case.
            ensure_no_wal_content(&building)?;
            fs::rename(&building, &path)
                .map_err(|e| TenantDbError::io("publishing template", e))?;
            cleanup_sidecars(&building);
            Ok(())
        }
    };
    let joined = tokio::task::spawn_blocking(finish).await;
    match joined {
        Ok(r) => r,
        Err(_) => Err(TenantDbError::Closed),
    }
}

async fn build_into(path: &Path, schema_sql: &str, version: i64) -> Result<(), TenantDbError> {
    let db = TenantDb::open(path, TenantDbOptions::default()).await?;
    let sql = schema_sql.to_owned();
    let built = db
        .transaction(move |tx| {
            tx.execute_batch(&sql)?;
            tx.execute(
                "CREATE TABLE schema_version (\
                 singleton INTEGER PRIMARY KEY CHECK (singleton = 1), \
                 version INTEGER NOT NULL)",
                Vec::<Value>::new(),
            )?;
            tx.execute(
                "INSERT INTO schema_version (singleton, version) VALUES (1, ?1)",
                vec![Value::Integer(version)],
            )?;
            Ok::<(), TenantDbError>(())
        })
        .await;
    // Close (checkpoint + join) even when the build failed.
    let closed = db.close().await;
    built?;
    closed
}

/// Copy `template_path` to `dest_path` as a new tenant database. Never
/// overwrites: fails with `AlreadyExists` if `dest_path` exists, and races
/// between provisioners of the same destination have exactly one winner. The
/// copy is fsynced and published atomically.
pub async fn provision_from_template(
    template_path: impl AsRef<Path>,
    dest_path: impl AsRef<Path>,
) -> Result<(), TenantDbError> {
    let template = template_path.as_ref().to_path_buf();
    let dest = dest_path.as_ref().to_path_buf();
    tokio::task::spawn_blocking(move || provision_blocking(&template, &dest))
        .await
        .map_err(|_| TenantDbError::Closed)?
}

fn provision_blocking(template: &Path, dest: &Path) -> Result<(), TenantDbError> {
    ensure_no_wal_content(template)?;
    if fs::symlink_metadata(dest).is_ok() {
        return Err(TenantDbError::io(
            format!("tenant database {} already exists", dest.display()),
            std::io::Error::from(ErrorKind::AlreadyExists),
        ));
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| TenantDbError::io("creating tenant dir", e))?;
    }
    let tmp = with_suffix(
        dest,
        &format!(
            ".provisioning-{}-{}",
            std::process::id(),
            TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ),
    );
    let copied = fs::copy(template, &tmp)
        .and_then(|_| fs::File::open(&tmp).and_then(|f| f.sync_all()))
        .map_err(|e| TenantDbError::io(format!("copying template to {}", tmp.display()), e));
    if let Err(e) = copied {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    // hard_link fails if dest exists, so a concurrent winner is never clobbered.
    let published = fs::hard_link(&tmp, dest)
        .map_err(|e| TenantDbError::io(format!("publishing {}", dest.display()), e));
    let _ = fs::remove_file(&tmp);
    published
}

fn ensure_no_wal_content(db: &Path) -> Result<(), TenantDbError> {
    if fs::metadata(db).is_err() {
        return Err(TenantDbError::io(
            format!("template {} missing", db.display()),
            std::io::Error::from(ErrorKind::NotFound),
        ));
    }
    let wal = with_suffix(db, "-wal");
    match fs::metadata(&wal) {
        Ok(m) if m.len() > 0 => Err(TenantDbError::io(
            format!("template {} has an non-empty WAL", db.display()),
            std::io::Error::from(ErrorKind::InvalidData),
        )),
        _ => Ok(()),
    }
}

fn cleanup_sidecars(db: &Path) {
    for suffix in ["-wal", "-shm"] {
        let _ = fs::remove_file(with_suffix(db, suffix));
    }
}

fn cleanup(db: &Path) {
    let _ = fs::remove_file(db);
    cleanup_sidecars(db);
}
