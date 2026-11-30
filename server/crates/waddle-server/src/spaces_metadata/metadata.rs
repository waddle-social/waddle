//! Implementation behind the parent module facade.

use super::async_trait;
use super::runtime_attach::{ColumnContract, ColumnKind, IndexContract, TableContract};
use super::schema;
use super::Arc;
use super::BareJid;
use super::Error;
use super::Path;
use super::SpaceNode;
use super::{info, instrument};
use super::{Database, DatabaseConfig, DatabaseDriver, IntoParams};

/// Typed payload for a row in `spaces_metadata`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpaceMetadata {
    pub space_jid: BareJid,
    pub space_node: SpaceNode,
    pub name: String,
    pub description: Option<String>,
    pub icon_url: Option<String>,
    /// Unix seconds.
    pub created_at: i64,
    /// Unix seconds.
    pub updated_at: i64,
}

impl SpaceMetadata {
    /// The Spaces service this Space belongs to: the bare JID of the service
    /// domain `space_jid` is at. A Space is identified by its service and its
    /// node together; two Spaces services (one per tenant) can each hold a
    /// node of the same name.
    pub fn service_jid(&self) -> BareJid {
        space_service_jid(&self.space_jid)
    }
}

/// The Spaces service (`spaces.<domain>`) the Space at `space_jid` belongs to.
pub fn space_service_jid(space_jid: &BareJid) -> BareJid {
    BareJid::from_parts(None, space_jid.domain())
}

/// Errors returned by [`SpacesMetadataStore`] implementations.
#[derive(Debug, Error)]
pub enum SpacesMetadataError {
    #[error("spaces metadata storage error: {0}")]
    Storage(String),
    #[error("invalid space JID '{raw}': {source}")]
    InvalidJid {
        raw: String,
        #[source]
        source: jid::Error,
    },
}

/// Storage contract for spaces metadata. Admin V2's `spaces:create` /
/// `spaces:update` / `spaces:delete` handlers (added in a follow-up PR)
/// reach the table through this trait so the wire layer never speaks SQL
/// directly.
#[async_trait]
pub trait SpacesMetadataStore: Send + Sync {
    /// Fetch the metadata row for `space_jid` (`Ok(None)` when absent).
    async fn get(&self, space_jid: &BareJid) -> Result<Option<SpaceMetadata>, SpacesMetadataError>;

    /// Fetch the metadata row for the exact XEP-0060 Spaces node id on the
    /// Spaces service `service_jid`.
    async fn get_by_node(
        &self,
        service_jid: &BareJid,
        space_node: &SpaceNode,
    ) -> Result<Option<SpaceMetadata>, SpacesMetadataError>;

    /// Insert or replace the metadata row keyed by the Spaces service and
    /// node of `metadata` (its `space_jid`'s domain and `space_node`).
    ///
    /// On conflict the row is overwritten; the caller is responsible for
    /// supplying a monotonically-correct `updated_at` (typically
    /// `time::now_unix_seconds()` at the request boundary).
    async fn upsert(&self, metadata: &SpaceMetadata) -> Result<(), SpacesMetadataError>;

    /// Delete the metadata row for `space_jid`.
    ///
    /// Returns `true` when a row was removed, `false` when no row matched.
    async fn delete(&self, space_jid: &BareJid) -> Result<bool, SpacesMetadataError>;

    /// Delete the metadata row for the exact XEP-0060 Spaces node id on the
    /// Spaces service `service_jid`.
    async fn delete_by_node(
        &self,
        service_jid: &BareJid,
        space_node: &SpaceNode,
    ) -> Result<bool, SpacesMetadataError>;

    /// Return every metadata row of the Spaces service `service_jid`, ordered
    /// by ascending `created_at` so callers see rows in insertion order.
    /// Pagination is intentionally out of scope here; the wire layer (admin
    /// V2 retry) layers cursors on top.
    async fn list(&self, service_jid: &BareJid) -> Result<Vec<SpaceMetadata>, SpacesMetadataError>;
}

/// SQLx-backed [`SpacesMetadataStore`].
#[derive(Clone)]
pub struct DatabaseSpacesMetadataStore {
    pub(in crate::spaces_metadata) db: Database,
}

const SPACES_METADATA_COLUMNS: &[ColumnContract] = &[
    ColumnContract::plain("service_jid", ColumnKind::Text, true),
    ColumnContract::plain("space_node", ColumnKind::Text, true),
    ColumnContract::plain("space_jid", ColumnKind::Text, true),
    ColumnContract::plain("name", ColumnKind::Text, true),
    ColumnContract::plain("description", ColumnKind::Text, false),
    ColumnContract::plain("icon_url", ColumnKind::Text, false),
    ColumnContract::plain("created_at", ColumnKind::Bigint, true),
    ColumnContract::plain("updated_at", ColumnKind::Bigint, true),
];

const SPACES_METADATA_INDEXES: &[IndexContract] = &[
    IndexContract {
        name: "idx_spaces_metadata_created_at",
        unique: false,
        columns: &["service_jid", "created_at", "space_node"],
    },
    IndexContract {
        name: "idx_spaces_metadata_space_jid",
        unique: false,
        columns: &["space_jid"],
    },
];

pub(crate) const SPACES_METADATA_CONTRACT: TableContract = TableContract {
    name: "spaces_metadata",
    columns: SPACES_METADATA_COLUMNS,
    primary_key: &["service_jid", "space_node"],
    indexes: SPACES_METADATA_INDEXES,
};

impl DatabaseSpacesMetadataStore {
    pub fn database(&self) -> Database {
        self.db.clone()
    }

    /// Open (or create) the spaces-metadata storage at `database_url`.
    /// When `None`, an ephemeral in-memory SQLite database is used. PostgreSQL
    /// uses the legacy raw initializer and invalidates the restricted-runtime
    /// preparation marker before changing schema.
    pub async fn open(database_url: Option<&str>) -> Result<Self, SpacesMetadataError> {
        let db = match database_url {
            Some(url) => super::open_database(url).await?,
            None => Database::in_memory("spaces_metadata")
                .await
                .map_err(|error| SpacesMetadataError::Storage(error.to_string()))?,
        };
        Self::initialize_owner(db).await
    }

    /// Run the legacy raw initializer using this exact database handle.
    /// PostgreSQL changes invalidate the paired-store preparation marker in
    /// the same gated transaction. Restricted runtime preparation must use
    /// [`crate::spaces_metadata::prepare_space_stores_owner`] instead.
    pub async fn initialize_owner(db: Database) -> Result<Self, SpacesMetadataError> {
        let store = Self { db };
        schema::initialize(&store).await?;
        info!(driver = ?store.db.driver(), "Spaces metadata storage initialized");
        Ok(store)
    }

    /// Attach to an owner-prepared store through the exact physically
    /// attested PostgreSQL main-pool handle. This path is read-only and never
    /// opens a URL or applies schema DDL.
    pub async fn attach_existing(db: Database) -> Result<Self, super::SpaceStoreAttachError> {
        super::runtime_attach::verify_attested_store(&db, &SPACES_METADATA_CONTRACT).await?;
        Ok(Self { db })
    }

    pub(crate) async fn execute(
        &self,
        sql: &str,
        params: impl IntoParams,
    ) -> Result<u64, SpacesMetadataError> {
        let conn = self
            .db
            .guard()
            .await
            .map_err(|error| SpacesMetadataError::Storage(error.to_string()))?;
        conn.execute(sql, params)
            .await
            .map_err(|error| SpacesMetadataError::Storage(error.to_string()))
    }

    pub(crate) async fn query(
        &self,
        sql: &str,
        params: impl IntoParams,
    ) -> Result<crate::db::Rows, SpacesMetadataError> {
        let conn = self
            .db
            .guard()
            .await
            .map_err(|error| SpacesMetadataError::Storage(error.to_string()))?;
        conn.query(sql, params)
            .await
            .map_err(|error| SpacesMetadataError::Storage(error.to_string()))
    }
}

/// Build a trait-object [`SpacesMetadataStore`] for `AppState`. Mirrors
/// [`crate::inbox::build_inbox_storage`].
pub async fn build_spaces_metadata_store(
    database_url: Option<String>,
) -> Result<Arc<dyn SpacesMetadataStore>, SpacesMetadataError> {
    Ok(Arc::new(
        DatabaseSpacesMetadataStore::open(database_url.as_deref()).await?,
    ))
}

pub(in crate::spaces_metadata) async fn open_database(
    database_url: &str,
) -> Result<Database, SpacesMetadataError> {
    super::ensure_sqlite_parent_dir(database_url)?;
    let driver = super::infer_database_driver(database_url)?;
    Database::from_config(
        "spaces_metadata",
        &DatabaseConfig::new(driver, database_url.to_string()),
    )
    .await
    .map_err(|error| SpacesMetadataError::Storage(error.to_string()))
}

pub(in crate::spaces_metadata) fn infer_database_driver(
    database_url: &str,
) -> Result<DatabaseDriver, SpacesMetadataError> {
    let lower = database_url.to_ascii_lowercase();
    if lower.starts_with("postgres://") || lower.starts_with("postgresql://") {
        return Ok(DatabaseDriver::Postgres);
    }
    if lower.starts_with("sqlite:") {
        return Ok(DatabaseDriver::Sqlite);
    }
    Err(SpacesMetadataError::Storage(format!(
        "unsupported spaces metadata database URL '{database_url}': expected sqlite: or postgres://"
    )))
}

pub(in crate::spaces_metadata) fn ensure_sqlite_parent_dir(
    database_url: &str,
) -> Result<(), SpacesMetadataError> {
    let Some(path) = super::sqlite_database_path(database_url) else {
        return Ok(());
    };

    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)
            .map_err(|error| SpacesMetadataError::Storage(error.to_string()))?;
    }
    Ok(())
}

pub(in crate::spaces_metadata) fn sqlite_database_path(database_url: &str) -> Option<&Path> {
    let path = database_url
        .strip_prefix("sqlite://")
        .or_else(|| database_url.strip_prefix("sqlite:"))?;
    if path.is_empty() || path.starts_with(":memory:") || path.starts_with("file:") {
        return None;
    }
    Some(Path::new(path))
}

pub(in crate::spaces_metadata) fn decode_row(
    row: &crate::db::Row,
) -> Result<SpaceMetadata, SpacesMetadataError> {
    let space_jid_raw: String = row
        .get(0)
        .map_err(|error| SpacesMetadataError::Storage(error.to_string()))?;
    let space_jid: BareJid =
        space_jid_raw
            .parse()
            .map_err(|error: jid::Error| SpacesMetadataError::InvalidJid {
                raw: space_jid_raw.clone(),
                source: error,
            })?;
    let space_node: String = row
        .get(1)
        .map_err(|error| SpacesMetadataError::Storage(error.to_string()))?;
    let name: String = row
        .get(2)
        .map_err(|error| SpacesMetadataError::Storage(error.to_string()))?;
    let description: Option<String> = row
        .get(3)
        .map_err(|error| SpacesMetadataError::Storage(error.to_string()))?;
    let icon_url: Option<String> = row
        .get(4)
        .map_err(|error| SpacesMetadataError::Storage(error.to_string()))?;
    let created_at: i64 = row
        .get(5)
        .map_err(|error| SpacesMetadataError::Storage(error.to_string()))?;
    let updated_at: i64 = row
        .get(6)
        .map_err(|error| SpacesMetadataError::Storage(error.to_string()))?;
    Ok(SpaceMetadata {
        space_jid,
        space_node: SpaceNode::from(space_node),
        name,
        description,
        icon_url,
        created_at,
        updated_at,
    })
}

pub(in crate::spaces_metadata) const SELECT_COLS: &str =
    "space_jid, space_node, name, description, icon_url, created_at, updated_at";

#[async_trait]
impl SpacesMetadataStore for DatabaseSpacesMetadataStore {
    #[instrument(skip(self, space_jid), fields(space = %space_jid))]
    async fn get(&self, space_jid: &BareJid) -> Result<Option<SpaceMetadata>, SpacesMetadataError> {
        let sql = format!(
            "SELECT {} FROM spaces_metadata WHERE space_jid = ?",
            super::SELECT_COLS
        );
        let mut rows = self
            .query(&sql, crate::db_params![space_jid.to_string()])
            .await?;
        let Some(row) = rows
            .next()
            .await
            .map_err(|error| SpacesMetadataError::Storage(error.to_string()))?
        else {
            return Ok(None);
        };
        Ok(Some(super::decode_row(&row)?))
    }

    #[instrument(skip(self), fields(service = %service_jid, space_node = %space_node))]
    async fn get_by_node(
        &self,
        service_jid: &BareJid,
        space_node: &SpaceNode,
    ) -> Result<Option<SpaceMetadata>, SpacesMetadataError> {
        let sql = format!(
            "SELECT {SELECT_COLS} FROM spaces_metadata WHERE service_jid = ? AND space_node = ?"
        );
        let mut rows = self
            .query(
                &sql,
                crate::db_params![service_jid.to_string(), space_node.as_str()],
            )
            .await?;
        let Some(row) = rows
            .next()
            .await
            .map_err(|error| SpacesMetadataError::Storage(error.to_string()))?
        else {
            return Ok(None);
        };
        Ok(Some(decode_row(&row)?))
    }

    #[instrument(skip(self, metadata), fields(space = %metadata.space_jid))]
    async fn upsert(&self, metadata: &SpaceMetadata) -> Result<(), SpacesMetadataError> {
        let sql = r#"
            INSERT INTO spaces_metadata (
                service_jid, space_jid, space_node, name, description, icon_url,
                created_at, updated_at
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(service_jid, space_node) DO UPDATE SET
                space_jid = excluded.space_jid,
                name = excluded.name,
                description = excluded.description,
                icon_url = excluded.icon_url,
                updated_at = excluded.updated_at
        "#;
        self.execute(
            sql,
            crate::db_params![
                metadata.service_jid().to_string(),
                metadata.space_jid.to_string(),
                metadata.space_node.as_str(),
                metadata.name.clone(),
                metadata.description.clone(),
                metadata.icon_url.clone(),
                metadata.created_at,
                metadata.updated_at,
            ],
        )
        .await?;
        Ok(())
    }

    #[instrument(skip(self, space_jid), fields(space = %space_jid))]
    async fn delete(&self, space_jid: &BareJid) -> Result<bool, SpacesMetadataError> {
        let affected = self
            .execute(
                "DELETE FROM spaces_metadata WHERE space_jid = ?",
                crate::db_params![space_jid.to_string()],
            )
            .await?;
        Ok(affected > 0)
    }

    #[instrument(skip(self), fields(service = %service_jid, space_node = %space_node))]
    async fn delete_by_node(
        &self,
        service_jid: &BareJid,
        space_node: &SpaceNode,
    ) -> Result<bool, SpacesMetadataError> {
        let affected = self
            .execute(
                "DELETE FROM spaces_metadata WHERE service_jid = ? AND space_node = ?",
                crate::db_params![service_jid.to_string(), space_node.as_str()],
            )
            .await?;
        Ok(affected > 0)
    }

    #[instrument(skip(self), fields(service = %service_jid))]
    async fn list(&self, service_jid: &BareJid) -> Result<Vec<SpaceMetadata>, SpacesMetadataError> {
        let sql = format!(
            "SELECT {SELECT_COLS} FROM spaces_metadata WHERE service_jid = ? \
             ORDER BY created_at ASC, space_node ASC"
        );
        let mut rows = self
            .query(&sql, crate::db_params![service_jid.to_string()])
            .await?;
        let mut out = Vec::new();
        while let Some(row) = rows
            .next()
            .await
            .map_err(|error| SpacesMetadataError::Storage(error.to_string()))?
        {
            out.push(decode_row(&row)?);
        }
        Ok(out)
    }
}
