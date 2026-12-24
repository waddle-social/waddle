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
//! The XEP-0198 durable session authority and the account binding rows that
//! reference its sessions are here as well: a stream of the tenant's
//! accounts keeps its stream-management state in the tenant's file.
//!
//! The tenant's ingress authority is here too, once the running server has
//! derived it from the deployment's ([`TenantServices::ingress`]): it
//! commits the ingress journal, the archive, the inbox, pending delivery,
//! the stream-management appends and the receipts of the tenant's stanzas
//! in one transaction on this database.
//!
//! The deployment-database outbox stores (notification candidates and
//! outbox, call teardown, room effects) are here as well, drained per tenant.
//! The shared call/moderation audit trail also lives here, with retention
//! operating on the owning tenant's database only.
//!
//! Still on the deployment's shared objects: the room registry, the
//! permission actor, VAPID keys, the Push Service store and its publish
//! jobs, lineage, and every consumer that reads `AppState` instead of its
//! tenant's runtime. The default tenant keeps the shared pool
//! until the storage switch.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use waddle_broker_core::identity::TenantId;
use waddle_tenancy::tenant_schema::{TENANT_BASELINE_SQL, TENANT_SCHEMA_VERSION};
use waddle_tenancy::{build_template, provision_from_template, TenantDb, TenantDbOptions};

use crate::account_bindings::{AccountBindingStoreError, DatabaseAccountBindingStore};
use crate::audit_trail::AuditTrailStore;
use crate::call_binding::CallBindingStore;
use crate::call_teardown_outbox::{CallTeardownOutboxError, CallTeardownOutboxStore};
use crate::channel_space_links::{ChannelSpaceLinkError, DatabaseChannelSpaceLinkStore};
use crate::db::lineage::LineageUuid;
use crate::db::{Database, DatabaseMamStorage, DatabasePool};
use crate::inbox::DatabaseInboxStorage;
use crate::ingress::IngressAuthority;
use crate::notification_outbox::{NotificationOutboxError, NotificationOutboxStore};
use crate::pending_delivery::DatabasePendingDeliveryStorage;
use crate::pubsub::DatabasePubSubStorage;
use crate::push_registrations::DatabasePushRegistrationStore;
use crate::room_effect_outbox::{RoomEffectOutboxError, RoomEffectOutboxStore};
use crate::sm_authority::{DurableSmError, DurableSmSelection, DurableSmStore, LifecycleError};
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
    #[error("durable stream-management authority: {0}")]
    DurableStreamManagement(#[from] DurableSmError),
    #[error("detaching the sessions of a previous process: {0}")]
    DetachPreviousOwners(#[from] LifecycleError),
    #[error("account binding store: {0}")]
    AccountBindings(#[from] AccountBindingStoreError),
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
    /// The XEP-0198 durable session authority of the tenant's accounts.
    pub durable_sm: Arc<DurableSmStore>,
    /// The resource bindings of the tenant's accounts, which reference
    /// their durable sessions.
    pub account_bindings: Arc<DatabaseAccountBindingStore>,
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
    /// Durable call incarnations and SFU provider generations of this tenant.
    pub call_bindings: CallBindingStore,
    /// Immutable audit history, never shared with another tenant.
    pub audit_trail: AuditTrailStore,
    /// Durable per-room mutation effects on the tenant database.
    pub room_effect_outbox: Arc<RoomEffectOutboxStore>,
    /// The tenant's ingress authority, on this database. Derived from the
    /// deployment's authority the first time the running server resolves
    /// the tenant's, after the database was opened and its lineage
    /// verified; dropped (and drained by whoever releases the tenant) with
    /// these services.
    ingress: std::sync::OnceLock<Arc<IngressAuthority>>,
    /// The lineage this database was verified under. Unset while it is not
    /// verified: the default tenant may serve before it is enrolled.
    lineage: std::sync::OnceLock<LineageUuid>,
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
        let durable_sm = Arc::clone(DurableSmSelection::from_baseline_database(&db)?.store());
        let account_bindings = Arc::new(DatabaseAccountBindingStore::from_baseline_database(
            db.clone(),
        )?);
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
        let call_bindings = CallBindingStore::new(db.clone());
        let audit_trail = AuditTrailStore::new(db.clone());
        Ok(Self {
            notification_outbox,
            call_teardown_outbox,
            call_bindings,
            room_effect_outbox,
            audit_trail,
            mam_storage,
            db: Arc::new(DatabasePool::from_database(db)),
            sm_persistence,
            durable_sm,
            account_bindings,
            pending_delivery_storage,
            threads_storage,
            push_registration_store,
            inbox_storage,
            pubsub_storage,
            spaces_metadata_store,
            channel_space_link_store,
            ingress: std::sync::OnceLock::new(),
            lineage: std::sync::OnceLock::new(),
        })
    }

    /// Keep the lineage this database was verified under. The first stays: a
    /// lineage changes only between two openings.
    pub(crate) fn note_lineage(&self, lineage: LineageUuid) {
        let _ = self.lineage.set(lineage);
    }

    /// The lineage this database was verified under, if it was.
    pub fn lineage(&self) -> Option<LineageUuid> {
        self.lineage.get().copied()
    }

    /// The tenant's ingress authority, if it was derived.
    pub(crate) fn ingress(&self) -> Option<&Arc<IngressAuthority>> {
        self.ingress.get()
    }

    /// The tenant's ingress authority, derived from `deployment` on this
    /// database the first time it is asked for. The answer is the authority
    /// and whether this call derived it.
    pub(crate) fn ingress_from(
        &self,
        deployment: &IngressAuthority,
    ) -> (Arc<IngressAuthority>, bool) {
        let mut derived = false;
        let authority = self.ingress.get_or_init(|| {
            derived = true;
            Arc::new(deployment.for_tenant(self.db.global().clone()))
        });
        (Arc::clone(authority), derived)
    }
}

impl std::fmt::Debug for TenantServices {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TenantServices").finish_non_exhaustive()
    }
}

/// Opens each tenant's database under one data directory, provisioning a new
/// file from the baseline template, and builds its [`TenantServices`].
///
/// A factory stands for one process: its clones share the set of tenants
/// whose database this process has already taken over
/// ([`Self::detach_previous_owners_once`]).
#[derive(Debug, Clone)]
pub struct TenantServicesFactory {
    data_dir: PathBuf,
    options: TenantDbOptions,
    node_identity: SharedNodeIdentity,
    taken_over: Arc<Mutex<HashSet<TenantId>>>,
}

impl TenantServicesFactory {
    /// A factory storing `<data_dir>/<tenant>.db`. The baseline template is
    /// built once under `data_dir` if absent.
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
            options: TenantDbOptions::default().with_expected_schema_version(TENANT_SCHEMA_VERSION),
            node_identity: SharedNodeIdentity::new(NodeIdentity::local()),
            taken_over: Arc::new(Mutex::new(HashSet::new())),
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
    /// when the file does not exist. Nothing in the database is changed: its
    /// lineage is not verified yet.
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

    /// Record that this process already owns `tenant_id`'s database, whose
    /// previous owners were detached elsewhere (the default tenant's, at
    /// server startup).
    pub(crate) fn note_taken_over(&self, tenant_id: &TenantId) {
        if let Ok(mut taken_over) = self.taken_over.lock() {
            taken_over.insert(tenant_id.clone());
        }
    }

    /// Detach the durable SM sessions an earlier process left owned on
    /// `services`, the verified database of `tenant_id`, the first time this
    /// process opens it.
    ///
    /// Only the first open: no connection of this process can own a session
    /// of a database it has never opened, so every owned session belongs to
    /// a dead process. Once opened, connections of this process pin the
    /// tenant's sessions and outlive an eviction of its services, so a later
    /// re-open after an eviction leaves their sessions owned; those
    /// connections detach their own sessions when they close.
    pub(crate) async fn detach_previous_owners_once(
        &self,
        tenant_id: &TenantId,
        services: &TenantServices,
    ) -> Result<(), TenantServicesError> {
        let first = self
            .taken_over
            .lock()
            .map_or(true, |taken_over| !taken_over.contains(tenant_id));
        if !first {
            return Ok(());
        }
        let detached = services
            .durable_sm
            .detach_owners_of_previous_process(chrono::Utc::now())
            .await?;
        if detached > 0 {
            tracing::info!(
                tenant_id = %tenant_id,
                detached,
                "detached durable SM sessions owned by a previous process"
            );
        }
        self.note_taken_over(tenant_id);
        Ok(())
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

    async fn insert_owned_session(services: &TenantServices, session_id: &str) {
        let conn = services.db.global().guard().await.expect("guard");
        conn.execute(
            "INSERT INTO sm_durable_sessions (session_id, resume_token_sha256, full_jid, state, \
             generation, binding, bare_jid, auth_context_id, auth_context_version, \
             principal_auth_epoch, inbound_handled, outbound_acked, \
             outbound_exposure_ceiling, outbound_appended, outbound_unacked_bytes, \
             max_resume_secs, enable_operation, last_operation, updated_at_ms) \
             VALUES (?, ?, 'u@a.example/r', 1, 1, 'binding', 'u@a.example', 'context', 1, 1, \
             0, 0, 0, 0, 0, 300, 'enable', 'enable', 0)",
            waddle_db::db_params![session_id.to_owned(), format!("token-{session_id}")],
        )
        .await
        .expect("insert owned session");
    }

    async fn session_state(services: &TenantServices, session_id: &str) -> i64 {
        let conn = services.db.global().guard().await.expect("guard");
        let mut rows = conn
            .query(
                "SELECT state FROM sm_durable_sessions WHERE session_id = ?",
                waddle_db::db_params![session_id.to_owned()],
            )
            .await
            .expect("query");
        let row = rows.next().await.expect("next").expect("row");
        row.get::<i64>(0).expect("state")
    }

    #[tokio::test]
    async fn only_the_first_open_in_a_process_detaches_previous_owners() {
        let dir = tempfile::tempdir().expect("tempdir");
        let tenant = id("a.example");
        let factory = TenantServicesFactory::new(dir.path());
        let services = factory.open(&tenant).await.expect("open");
        insert_owned_session(&services, "previous").await;
        // Opening alone changes nothing.
        assert_eq!(session_state(&services, "previous").await, 1);
        factory
            .detach_previous_owners_once(&tenant, &services)
            .await
            .expect("take over");
        assert_eq!(session_state(&services, "previous").await, 2);

        // A connection of this process owns a session; the tenant is
        // evicted and opened again by a clone of the factory.
        insert_owned_session(&services, "live").await;
        drop(services);
        let reopened = factory.clone().open(&tenant).await.expect("reopen");
        factory
            .clone()
            .detach_previous_owners_once(&tenant, &reopened)
            .await
            .expect("re-open");
        assert_eq!(
            session_state(&reopened, "live").await,
            1,
            "a live connection's session survives a re-open"
        );
    }
}
