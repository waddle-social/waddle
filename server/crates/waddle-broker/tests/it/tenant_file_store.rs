//! A [`TenantStore`] over per-tenant Turso database files, for the suites that
//! exercise the broker's tenant deletion cascade. It provisions
//! `<data_dir>/<tenant>.db` from the production baseline template, as the
//! server's tenant runtime does, and purges the file (and its WAL/SHM
//! siblings) on deletion. It has no fencing: the cascade does not need any.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use waddle_broker_core::identity::TenantId;
use waddle_broker_core::store::{
    StorageBackendKind, TenantDbHandle, TenantQueryScope, TenantStore, TenantStoreError,
};
use waddle_tenancy::tenant_schema::{TENANT_BASELINE_SQL, TENANT_SCHEMA_VERSION};
use waddle_tenancy::{build_template, provision_from_template};

pub struct FileTenantStore {
    data_dir: PathBuf,
}

impl FileTenantStore {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
        }
    }

    pub fn tenant_db_path(&self, tenant_id: &TenantId) -> PathBuf {
        self.data_dir.join(format!("{}.db", tenant_id.as_str()))
    }
}

fn backend_error(context: &str, err: impl std::fmt::Display) -> TenantStoreError {
    TenantStoreError::Backend(format!("{context}: {err}"))
}

async fn remove_if_present(path: &Path) -> Result<(), TenantStoreError> {
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(backend_error(&format!("remove {}", path.display()), err)),
    }
}

#[async_trait]
impl TenantStore for FileTenantStore {
    fn backend_kind(&self) -> StorageBackendKind {
        StorageBackendKind::TursoWal
    }

    async fn provision_tenant(&self, tenant_id: &TenantId) -> Result<(), TenantStoreError> {
        let path = self.tenant_db_path(tenant_id);
        if path.exists() {
            return Err(TenantStoreError::TenantAlreadyExists(tenant_id.clone()));
        }
        tokio::fs::create_dir_all(&self.data_dir)
            .await
            .map_err(|err| backend_error("create the tenant data directory", err))?;
        let template = self.data_dir.join("template.db");
        if !template.exists() {
            build_template(&template, TENANT_BASELINE_SQL, TENANT_SCHEMA_VERSION)
                .await
                .map_err(|err| backend_error("build the baseline template", err))?;
        }
        provision_from_template(&template, &path)
            .await
            .map_err(|err| backend_error("provision the tenant database", err))
    }

    async fn open_tenant(
        &self,
        _scope: &TenantQueryScope,
    ) -> Result<TenantDbHandle, TenantStoreError> {
        Err(TenantStoreError::Backend(
            "FileTenantStore does not open fenced handles".to_owned(),
        ))
    }

    async fn verify_write_fence(&self, _scope: &TenantQueryScope) -> Result<(), TenantStoreError> {
        Err(TenantStoreError::Backend(
            "FileTenantStore does not verify write fences".to_owned(),
        ))
    }

    async fn checkpoint_and_release(&self, _tenant_id: &TenantId) -> Result<(), TenantStoreError> {
        Ok(())
    }

    async fn delete_tenant(&self, tenant_id: &TenantId) -> Result<(), TenantStoreError> {
        let db = self.tenant_db_path(tenant_id);
        for suffix in ["", "-wal", "-shm"] {
            let mut path = db.as_os_str().to_owned();
            path.push(suffix);
            remove_if_present(Path::new(&path)).await?;
        }
        Ok(())
    }
}
