//! Explicit, auditable purge of one tenant's server-side data.
//!
//! The operator's `WaddleTenant` `deletionPolicy: Purge` writes a purge request
//! into the `<server>-tenants` ConfigMap as `<tenantId>.purge`
//! (`waddle.social/tenant-purge/v1`). That file is the only thing that can make
//! this server delete a tenant's data. A tenant that merely disappears from
//! `WADDLE_TENANTS_DIR` is evicted and keeps its database and uploads.
//!
//! A request is acted on only when all of these hold; any doubt leaves the
//! data in place:
//!
//! - the file parses, names a valid `tenantId` equal to its own file stem, and
//!   carries only the scopes this server knows (`database`, `uploads`,
//!   `broker`);
//! - the same snapshot of the directory has no manifest for that tenant (a
//!   manifest, even an unreadable or invalid one, means the tenant was
//!   re-admitted and its data is live) and the tenant is not the default
//!   tenant;
//! - no purge of this `tenantUid` is recorded yet.
//!
//! The purge stops the tenant's runtime first (its services are released and
//! its database is closed), then deletes the tenant's own database files
//! (`<data_dir>/<tenantId>.db` and its WAL sidecars) and every blob under
//! `<tenantId>/` in the blob store, and last writes a record to
//! `<data_dir>/purged/<tenantId>.json`. The record is both the audit trail and
//! the once-per-`tenantUid` guard; it is written only after every deletion
//! succeeded, so a failed purge is retried and a repeated one is a no-op.
//!
//! The `broker` scope destroys that one tenant's broker custody
//! ([`waddle_broker::custody::BrokerCustodyService::purge_tenant_custody`]):
//! its credential vault envelopes and enrollment nonces are deleted and its
//! KMS wrapping secrets destroyed, by `tenant_id`, in the deployment-wide
//! vault. The destruction ledger is append-only, so the destruction is
//! recorded by appending entries for this tenant; no ledger history is
//! deleted and no other tenant's rows are read or written. A `broker` scope
//! with no broker custody service running fails the purge (it is retried), so
//! the record never claims credentials were destroyed that were not.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use waddle_broker::custody::BrokerCustodyService;
use waddle_broker::BrokerError;
use waddle_broker_core::identity::TenantId;

use crate::db::{Database, DatabaseError};
use crate::storage::{BlobStorage, StorageError};

/// `apiVersion` of the purge request document the operator writes.
pub const PURGE_REQUEST_API_VERSION: &str = "waddle.social/tenant-purge/v1";
/// File extension of a purge request in `WADDLE_TENANTS_DIR`
/// (`<tenantId>.purge`).
pub const PURGE_REQUEST_EXTENSION: &str = "purge";
/// Directory under the data directory holding the purge records.
const PURGE_RECORD_DIR: &str = "purged";
/// Database file name suffixes owned by one tenant database: the main file and
/// its journal sidecars. Matching is exact; a prefix scan could reach another
/// tenant whose id begins `<tenantId>.db-`.
const DATABASE_FILE_SUFFIXES: [&str; 5] = [".db", ".db-wal", ".db-shm", ".db-journal", ".db-log"];
/// The base name the data directory's baseline template uses; never a tenant.
const TEMPLATE_STEM: &str = "template";
const MAX_UID_BYTES: usize = 128;

/// Server-side data a purge request names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TenantPurgeScope {
    /// The tenant's database file.
    Database,
    /// The tenant's blobs under `<tenantId>/`.
    Uploads,
    /// The tenant's broker credential vault rows and KMS keys; the
    /// destruction is appended to the destruction ledger.
    Broker,
}

/// A parsed purge request (`<tenantId>.purge`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TenantPurgeRequest {
    pub api_version: String,
    pub tenant_id: TenantId,
    /// UID of the deleted `WaddleTenant`: one purge per incarnation.
    pub tenant_uid: String,
    pub requested_at: String,
    pub scopes: Vec<TenantPurgeScope>,
    #[serde(default)]
    pub openfga_store_deleted: bool,
}

/// Why a purge request file is refused.
#[derive(Debug, thiserror::Error)]
pub enum PurgeRequestError {
    #[error("malformed purge request: {0}")]
    Malformed(#[from] serde_json::Error),
    #[error("unsupported purge request apiVersion '{0}'")]
    UnsupportedApiVersion(String),
    #[error("purge request for tenant '{declared}' is in the file for '{file}'")]
    TenantMismatch { declared: String, file: String },
    #[error("purge request has an empty or unsafe tenantUid")]
    InvalidTenantUid,
    #[error("purge request names no scopes")]
    NoScopes,
}

impl TenantPurgeRequest {
    /// Parse and validate the contents of `<file_stem>.purge`.
    ///
    /// # Errors
    /// Returns the first reason the request is not safe to act on.
    pub fn parse(file_stem: &str, raw: &[u8]) -> Result<Self, PurgeRequestError> {
        let request: Self = serde_json::from_slice(raw)?;
        if request.api_version != PURGE_REQUEST_API_VERSION {
            return Err(PurgeRequestError::UnsupportedApiVersion(
                request.api_version,
            ));
        }
        if request.tenant_id.as_str() != file_stem {
            return Err(PurgeRequestError::TenantMismatch {
                declared: request.tenant_id.to_string(),
                file: file_stem.to_owned(),
            });
        }
        let uid_ok = !request.tenant_uid.is_empty()
            && request.tenant_uid.len() <= MAX_UID_BYTES
            && request
                .tenant_uid
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-');
        if !uid_ok {
            return Err(PurgeRequestError::InvalidTenantUid);
        }
        if request.scopes.is_empty() {
            return Err(PurgeRequestError::NoScopes);
        }
        Ok(request)
    }
}

/// Why a purge did not complete. None of them deletes anything beyond what the
/// purge already removed; the request stays pending and is retried.
#[derive(Debug, thiserror::Error)]
pub enum TenantPurgeError {
    #[error("refusing to purge the default tenant '{0}'")]
    DefaultTenant(TenantId),
    #[error("refusing to purge reserved name '{0}'")]
    ReservedName(TenantId),
    #[error("the purge record {path} is unreadable or does not parse: {detail}")]
    AmbiguousRecord { path: PathBuf, detail: String },
    #[error("refusing to delete {path}: not a plain file")]
    NotAPlainFile { path: PathBuf },
    #[error("closing the tenant database: {0}")]
    CloseDatabase(#[from] DatabaseError),
    #[error("deleting uploads: {0}")]
    Uploads(#[from] StorageError),
    #[error("the request names the broker scope but no broker custody service is running")]
    BrokerUnavailable,
    #[error("destroying broker custody: {0}")]
    Broker(#[from] BrokerError),
    #[error("{what}: {source}")]
    Io {
        what: &'static str,
        source: std::io::Error,
    },
}

/// The audit record of one completed purge, kept at
/// `<data_dir>/purged/<tenantId>.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TenantPurgeRecord {
    pub tenant_id: TenantId,
    pub tenant_uid: String,
    pub requested_at: String,
    pub purged_at: String,
    /// Scopes whose data was deleted.
    pub purged: Vec<TenantPurgeScope>,
    pub database_files_removed: u64,
    pub blobs_removed: u64,
    /// Vault envelopes deleted by the `broker` scope.
    pub broker_envelopes_removed: u64,
}

/// What a purge request resulted in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TenantPurgeResult {
    /// The data was deleted and the record written.
    Purged(TenantPurgeRecord),
    /// This `tenantUid` was purged before; nothing was touched.
    AlreadyPurged,
}

/// Deletes one tenant's own database files and uploads. It holds no routing
/// state: the caller decides whether a request may run (see
/// [`crate::server::tenant_routing`]).
#[derive(Clone)]
pub struct TenantDataPurger {
    data_dir: PathBuf,
    blobs: Arc<dyn BlobStorage>,
    default_tenant: TenantId,
}

impl std::fmt::Debug for TenantDataPurger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TenantDataPurger")
            .field("data_dir", &self.data_dir)
            .finish_non_exhaustive()
    }
}

impl TenantDataPurger {
    #[must_use]
    pub fn new(data_dir: PathBuf, blobs: Arc<dyn BlobStorage>, default_tenant: TenantId) -> Self {
        Self {
            data_dir,
            blobs,
            default_tenant,
        }
    }

    fn record_path(&self, tenant_id: &TenantId) -> PathBuf {
        self.data_dir
            .join(PURGE_RECORD_DIR)
            .join(format!("{}.json", tenant_id.as_str()))
    }

    async fn read_record(
        &self,
        tenant_id: &TenantId,
    ) -> Result<Option<TenantPurgeRecord>, TenantPurgeError> {
        let path = self.record_path(tenant_id);
        match tokio::fs::read(&path).await {
            Ok(raw) => serde_json::from_slice(&raw).map(Some).map_err(|e| {
                TenantPurgeError::AmbiguousRecord {
                    path,
                    detail: e.to_string(),
                }
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(TenantPurgeError::AmbiguousRecord {
                path,
                detail: e.to_string(),
            }),
        }
    }

    async fn write_record(&self, record: &TenantPurgeRecord) -> Result<(), TenantPurgeError> {
        use tokio::io::AsyncWriteExt;
        let io = |what| move |source| TenantPurgeError::Io { what, source };
        let path = self.record_path(&record.tenant_id);
        let dir = self.data_dir.join(PURGE_RECORD_DIR);
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(io("creating the purge record directory"))?;
        let body = serde_json::to_vec_pretty(record).map_err(|e| TenantPurgeError::Io {
            what: "encoding the purge record",
            source: std::io::Error::other(e),
        })?;
        let tmp = path.with_extension("json.tmp");
        let mut file = tokio::fs::File::create(&tmp)
            .await
            .map_err(io("creating the purge record"))?;
        file.write_all(&body)
            .await
            .map_err(io("writing the purge record"))?;
        file.sync_all()
            .await
            .map_err(io("syncing the purge record"))?;
        drop(file);
        tokio::fs::rename(&tmp, &path)
            .await
            .map_err(io("publishing the purge record"))
    }

    /// Remove the tenant's database files; returns how many existed.
    async fn remove_database_files(&self, tenant_id: &TenantId) -> Result<u64, TenantPurgeError> {
        let mut removed = 0;
        for suffix in DATABASE_FILE_SUFFIXES {
            let path = self
                .data_dir
                .join(format!("{}{suffix}", tenant_id.as_str()));
            match tokio::fs::symlink_metadata(&path).await {
                Ok(meta) if meta.is_file() => {}
                Ok(_) => return Err(TenantPurgeError::NotAPlainFile { path }),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(source) => {
                    return Err(TenantPurgeError::Io {
                        what: "inspecting a tenant database file",
                        source,
                    })
                }
            }
            match tokio::fs::remove_file(&path).await {
                Ok(()) => removed += 1,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(source) => {
                    return Err(TenantPurgeError::Io {
                        what: "deleting a tenant database file",
                        source,
                    })
                }
            }
        }
        Ok(removed)
    }

    /// Delete the data `request` names for its tenant.
    ///
    /// `broker` is the running broker custody service; the `broker` scope
    /// needs it. `held` is the tenant's open database, if the process has one: it is
    /// closed first so its owner thread cannot write the file back. The caller
    /// has already stopped the tenant's runtime and checked that the tenant is
    /// not served.
    ///
    /// # Errors
    /// Any failure leaves the request pending (no record is written); a retry
    /// deletes what is left.
    pub async fn purge(
        &self,
        request: &TenantPurgeRequest,
        held: Option<&Database>,
        broker: Option<&BrokerCustodyService>,
    ) -> Result<TenantPurgeResult, TenantPurgeError> {
        let tenant_id = &request.tenant_id;
        if *tenant_id == self.default_tenant {
            return Err(TenantPurgeError::DefaultTenant(tenant_id.clone()));
        }
        if tenant_id.as_str() == TEMPLATE_STEM {
            return Err(TenantPurgeError::ReservedName(tenant_id.clone()));
        }
        if let Some(record) = self.read_record(tenant_id).await? {
            if record.tenant_uid == request.tenant_uid {
                return Ok(TenantPurgeResult::AlreadyPurged);
            }
        }
        if let Some(database) = held {
            database.close().await?;
        }

        let mut purged = Vec::new();
        let mut database_files_removed = 0;
        let mut blobs_removed = 0;
        let mut broker_envelopes_removed = 0;
        for scope in &request.scopes {
            match scope {
                TenantPurgeScope::Database => {
                    database_files_removed = self.remove_database_files(tenant_id).await?;
                    purged.push(*scope);
                }
                TenantPurgeScope::Uploads => {
                    blobs_removed = self
                        .blobs
                        .delete_prefix(&format!("{}/", tenant_id.as_str()))
                        .await?;
                    purged.push(*scope);
                }
                TenantPurgeScope::Broker => {
                    let broker = broker.ok_or(TenantPurgeError::BrokerUnavailable)?;
                    broker_envelopes_removed = broker
                        .purge_tenant_custody(tenant_id)
                        .await?
                        .envelopes_deleted;
                    purged.push(*scope);
                }
            }
        }

        let record = TenantPurgeRecord {
            tenant_id: tenant_id.clone(),
            tenant_uid: request.tenant_uid.clone(),
            requested_at: request.requested_at.clone(),
            purged_at: chrono::Utc::now().to_rfc3339(),
            purged,
            database_files_removed,
            blobs_removed,
            broker_envelopes_removed,
        };
        self.write_record(&record).await?;
        Ok(TenantPurgeResult::Purged(record))
    }

    /// The data directory the purger deletes database files from.
    #[must_use]
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }
}
