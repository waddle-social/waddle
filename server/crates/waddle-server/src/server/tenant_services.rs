//! Per-tenant storage services built on one tenant's Turso database
//! (ADR-0022 "Design" item 1, slice 1).
//!
//! [`TenantServices`] is the DB-backed subset of a
//! [`TenantRuntime`](crate::server::tenant_runtime::TenantRuntime): a
//! [`DatabasePool`] over the tenant's database plus the inbox, PubSub, Spaces
//! metadata and channel-link stores built on that same handle. The database
//! is provisioned from the consolidated baseline schema, so no store runs
//! schema DDL.
//!
//! The ingress-side stores that sit on the same database (stream-management
//! persistence, pending delivery, threads, push registrations) are here too,
//! so one ingress transaction stays inside one tenant file.
//!
//! The deployment-database outbox stores (notification candidates and
//! outbox, call teardown, room effects) are here as well, drained per tenant.
//!
//! Still on the deployment's shared objects: the room registry, the
//! permission actor, VAPID keys, the Push Service store and its publish
//! jobs, lineage, and every consumer that reads `AppState` instead of its
//! tenant's runtime. The default tenant keeps the shared pool
//! until the storage switch.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use waddle_broker_core::identity::TenantId;
use waddle_tenancy::tenant_schema::{TENANT_BASELINE_SQL, TENANT_SCHEMA_VERSION};
use waddle_tenancy::{build_template, provision_from_template, TenantDb, TenantDbOptions};

use crate::call_teardown_outbox::{CallTeardownOutboxError, CallTeardownOutboxStore};
use crate::channel_space_links::{ChannelSpaceLinkError, DatabaseChannelSpaceLinkStore};
use crate::db::{Database, DatabaseMamStorage, DatabasePool};
use crate::inbox::DatabaseInboxStorage;
use crate::notification_outbox::{NotificationOutboxError, NotificationOutboxStore};
use crate::pending_delivery::DatabasePendingDeliveryStorage;
use crate::pubsub::DatabasePubSubStorage;
use crate::push_registrations::DatabasePushRegistrationStore;
use crate::room_effect_outbox::{RoomEffectOutboxError, RoomEffectOutboxStore};
use crate::sm_persistence::DatabaseSmPersistence;
use crate::spaces_metadata::{DatabaseSpacesMetadataStore, SpacesMetadataError};
use crate::threads::storage::InboxBackedThreadsStorage;
use waddle_xmpp::inbox::storage::InboxStorageError;
use waddle_xmpp::ownership::{NodeIdentity, SharedNodeIdentity};
use waddle_xmpp::pending_delivery::storage::PendingStorageError;
use waddle_xmpp::push::PushError;
use waddle_xmpp::stream_management::persistence::SmPersistenceError;

/// Why a tenant's services could not be built.
#[derive(Debug, thiserror::Error)]
pub enum TenantServicesError {
    #[error("tenant database: {0}")]
    Database(#[from] waddle_tenancy::TenantDbError),
    #[error("inbox storage: {0}")]
    Inbox(#[from] InboxStorageError),
    #[error("pubsub storage: {0}")]
    PubSub(#[from] waddle_xmpp::XmppError),
    #[error("spaces metadata storage: {0}")]
    SpacesMetadata(#[from] SpacesMetadataError),
    #[error("channel-space link storage: {0}")]
    ChannelSpaceLinks(#[from] ChannelSpaceLinkError),
    #[error("stream-management persistence: {0}")]
    StreamManagement(#[from] SmPersistenceError),
    #[error("pending delivery storage: {0}")]
    PendingDelivery(#[from] PendingStorageError),
    #[error("push registration storage: {0}")]
    PushRegistrations(#[from] PushError),
    #[error("MAM storage: {0}")]
    Mam(#[from] waddle_xmpp::mam::MamStorageError),
    #[error("notification outbox: {0}")]
    NotificationOutbox(#[from] NotificationOutboxError),
    #[error("call teardown outbox: {0}")]
    CallTeardownOutbox(#[from] CallTeardownOutboxError),
    #[error("room effect outbox: {0}")]
    RoomEffectOutbox(#[from] RoomEffectOutboxError),
}

/// One tenant's DB-backed services, all on the tenant's own database.
pub struct TenantServices {
    pub db: Arc<DatabasePool>,
    pub inbox_storage: Arc<DatabaseInboxStorage>,
    pub pubsub_storage: Arc<DatabasePubSubStorage>,
    pub spaces_metadata_store: Arc<DatabaseSpacesMetadataStore>,
    pub channel_space_link_store: Arc<DatabaseChannelSpaceLinkStore>,
    /// XEP-0198 durable session persistence on the tenant database.
    pub sm_persistence: Arc<DatabaseSmPersistence>,
    /// XEP-0160 pending delivery on the tenant database.
    pub pending_delivery_storage: Arc<DatabasePendingDeliveryStorage>,
    /// Threads storage over the tenant's own inbox.
    pub threads_storage: Arc<InboxBackedThreadsStorage>,
    /// XEP-0357 push registrations on the tenant database.
    pub push_registration_store: Arc<DatabasePushRegistrationStore>,
    /// XEP-0313 archive on the tenant database.
    pub mam_storage: Arc<DatabaseMamStorage>,
    /// Notification candidates and the XEP-0357 outbox on the tenant database.
    pub notification_outbox: Arc<NotificationOutboxStore>,
    /// Durable LiveKit and Muji teardown intents on the tenant database.
    pub call_teardown_outbox: Arc<CallTeardownOutboxStore>,
    /// Durable per-room mutation effects on the tenant database.
    pub room_effect_outbox: Arc<RoomEffectOutboxStore>,
}

impl TenantServices {
    /// Build the services over an opened baseline-schema tenant database.
    pub fn from_tenant_db(name: &str, tenant_db: TenantDb) -> Result<Self, TenantServicesError> {
        Self::from_database(
            Database::from_tenant_db(name, tenant_db),
            SharedNodeIdentity::new(NodeIdentity::local()),
        )
    }

    pub(crate) fn from_database(
        db: Database,
        node_identity: SharedNodeIdentity,
    ) -> Result<Self, TenantServicesError> {
        let inbox_storage = Arc::new(DatabaseInboxStorage::from_baseline_database(db.clone())?);
        let pubsub_storage = Arc::new(DatabasePubSubStorage::from_baseline_database(db.clone())?);
        let spaces_metadata_store = Arc::new(DatabaseSpacesMetadataStore::from_baseline_database(
            db.clone(),
        )?);
        let channel_space_link_store = Arc::new(
            DatabaseChannelSpaceLinkStore::from_baseline_database(db.clone())?,
        );
        let threads_storage = Arc::new(InboxBackedThreadsStorage::new(
            Arc::clone(&inbox_storage) as Arc<dyn waddle_xmpp::inbox::storage::InboxStorage>
        ));
        let sm_persistence = Arc::new(DatabaseSmPersistence::from_baseline_database(db.clone())?);
        let pending_delivery_storage =
            Arc::new(DatabasePendingDeliveryStorage::from_baseline_database(
                db.clone(),
                waddle_xmpp::pending_delivery::QuotaPolicy::default_policy(),
            )?);
        let push_registration_store = Arc::new(
            DatabasePushRegistrationStore::from_baseline_database(db.clone())?,
        );
        let mam_storage = Arc::new(DatabaseMamStorage::from_baseline_database(db.clone())?);
        let notification_outbox =
            Arc::new(NotificationOutboxStore::from_baseline_database(db.clone())?);
        let call_teardown_outbox = Arc::new(CallTeardownOutboxStore::from_baseline_database(
            db.clone(),
            node_identity,
        )?);
        let room_effect_outbox =
            Arc::new(RoomEffectOutboxStore::from_baseline_database(db.clone())?);
        Ok(Self {
            notification_outbox,
            call_teardown_outbox,
            room_effect_outbox,
            mam_storage,
            db: Arc::new(DatabasePool::from_database(db)),
            sm_persistence,
            pending_delivery_storage,
            threads_storage,
            push_registration_store,
            inbox_storage,
            pubsub_storage,
            spaces_metadata_store,
            channel_space_link_store,
        })
    }
}

impl std::fmt::Debug for TenantServices {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TenantServices").finish_non_exhaustive()
    }
}

/// Opens each tenant's database under one data directory, provisioning a new
/// file from the baseline template, and builds its [`TenantServices`].
#[derive(Debug, Clone)]
pub struct TenantServicesFactory {
    data_dir: PathBuf,
    options: TenantDbOptions,
    node_identity: SharedNodeIdentity,
}

impl TenantServicesFactory {
    /// A factory storing `<data_dir>/<tenant>.db`. The baseline template is
    /// built once under `data_dir` if absent.
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
            options: TenantDbOptions::default().with_expected_schema_version(TENANT_SCHEMA_VERSION),
            node_identity: SharedNodeIdentity::new(NodeIdentity::local()),
        }
    }

    /// Stamp each tenant's call-teardown producers with `node_identity`, the
    /// one the deployment's own producers use.
    pub fn with_node_identity(mut self, node_identity: SharedNodeIdentity) -> Self {
        self.node_identity = node_identity;
        self
    }

    /// The directory holding every tenant's `<tenant>.db`.
    pub(crate) fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// `TenantId` is a validated lowercase DNS name, so it is a safe file name.
    fn tenant_path(&self, tenant_id: &TenantId) -> PathBuf {
        self.data_dir.join(format!("{}.db", tenant_id.as_str()))
    }

    async fn template(&self) -> Result<PathBuf, TenantServicesError> {
        let template = self.data_dir.join("template.db");
        if !Path::new(&template).exists() {
            build_template(&template, TENANT_BASELINE_SQL, TENANT_SCHEMA_VERSION).await?;
        }
        Ok(template)
    }

    /// Open `tenant_id`'s services, creating its database from the template
    /// when the file does not exist.
    pub async fn open(&self, tenant_id: &TenantId) -> Result<TenantServices, TenantServicesError> {
        let path = self.tenant_path(tenant_id);
        if !path.exists() {
            let template = self.template().await?;
            provision_from_template(&template, &path).await?;
        }
        let tenant_db = TenantDb::open(&path, self.options.clone()).await?;
        TenantServices::from_database(
            Database::from_tenant_db(tenant_id.as_str(), tenant_db),
            self.node_identity.clone(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use waddle_xmpp::pubsub::PubSubStorage;

    fn id(raw: &str) -> TenantId {
        TenantId::parse(raw).expect("tenant id")
    }

    #[tokio::test]
    async fn each_tenant_gets_its_own_database_and_stores() {
        let dir = tempfile::tempdir().expect("tempdir");
        let factory = TenantServicesFactory::new(dir.path());
        let a = factory.open(&id("a.example")).await.expect("a");
        let b = factory.open(&id("b.example")).await.expect("b");

        let owner: jid::BareJid = "owner@a.example".parse().expect("jid");
        a.pubsub_storage
            .get_or_create_node(&owner, "node")
            .await
            .expect("node in a");
        assert!(dir.path().join("a.example.db").exists());
        assert!(dir.path().join("b.example.db").exists());
        // b's PubSub store sees none of a's nodes.
        let (_, created) = b
            .pubsub_storage
            .get_or_create_node(&owner, "node")
            .await
            .expect("node in b");
        assert!(created, "b must not see a's node");
        assert!(a.db.global().schema_is_baseline());
    }

    #[tokio::test]
    async fn the_ingress_side_stores_run_on_the_tenant_database() {
        use waddle_xmpp::pending_delivery::storage::PendingDeliveryStorage;
        use waddle_xmpp::stream_management::persistence::SmPersistenceStorage;
        let dir = tempfile::tempdir().expect("tempdir");
        let services = TenantServicesFactory::new(dir.path())
            .open(&id("a.example"))
            .await
            .expect("open");
        // Each store reads its baseline table without any schema DDL.
        let jid: jid::BareJid = "u@a.example".parse().expect("jid");
        assert!(services
            .sm_persistence
            .list_all_sessions()
            .await
            .expect("sm")
            .is_empty());
        assert!(services
            .pending_delivery_storage
            .list(&jid)
            .await
            .expect("pending")
            .is_empty());
        let conn = services.db.global().guard().await.expect("guard");
        let mut rows = conn
            .query("SELECT COUNT(*) FROM push_registrations", ())
            .await
            .expect("push table");
        assert!(rows.next().await.expect("next").is_some());
    }

    #[tokio::test]
    async fn reopening_keeps_the_tenants_data() {
        let dir = tempfile::tempdir().expect("tempdir");
        let owner: jid::BareJid = "owner@a.example".parse().expect("jid");
        {
            let factory = TenantServicesFactory::new(dir.path());
            let services = factory.open(&id("a.example")).await.expect("open");
            services
                .pubsub_storage
                .get_or_create_node(&owner, "node")
                .await
                .expect("create");
        }
        let factory = TenantServicesFactory::new(dir.path());
        let services = factory.open(&id("a.example")).await.expect("reopen");
        let (_, created) = services
            .pubsub_storage
            .get_or_create_node(&owner, "node")
            .await
            .expect("lookup");
        assert!(!created);
    }
}
