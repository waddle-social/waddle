use jid::{BareJid, Jid};
use uuid::Uuid;
use waddle_server::config::LineageConfig;
use waddle_server::db::{lineage, Database, DatabaseConfig, IntoParams};
use waddle_server::ingress::{IngressStreamIdentity, IngressSubmission};
use waddle_server::ingress_uow::IngressUnitOfWork;
use waddle_xmpp::auth::{
    AuthContextId, AuthContextVersion, AuthenticatedPrincipalRef, PrincipalAuthEpoch,
};
use waddle_xmpp::ingress::{ConnectionGeneration, DigestContext, DigestInput, NormalizedTarget};
use xmpp_parsers::message::{Lang, Message, MessageType};

/// The occupant-id secret every fixture unit of work is bound to, so tests
/// that relay or rebuild invitations agree on the room's XEP-0421 id. The
/// bytes equal `ServerConfig`'s test secret, so a fixture authority and the
/// test WebSocket state derive the same id.
pub fn fixture_occupant_id_secret() -> waddle_xmpp::xep::xep0421::OccupantIdSecret {
    waddle_xmpp::xep::xep0421::OccupantIdSecret::try_new(
        b"test-occupant-id-secret-32-bytes-long".to_vec(),
    )
    .expect("fixture occupant-id secret")
}

pub struct IngressFixture {
    pub db: Database,
    pub uow: IngressUnitOfWork,
    pub principal: AuthenticatedPrincipalRef,
    lineage: LineageConfig,
    sqlite_directory: Option<tempfile::TempDir>,
}

impl IngressFixture {
    /// Attach ingress repositories to an already migrated, enrolled database.
    pub async fn existing(db: Database, lineage: LineageConfig) -> Self {
        let uow =
            IngressUnitOfWork::open(db.clone(), lineage.clone()).expect("ingress unit of work");
        uow.bind_occupant_id_secret(fixture_occupant_id_secret());
        let principal = AuthenticatedPrincipalRef::new(
            "romeo@example.com".parse().expect("sender"),
            AuthContextId::new(Uuid::new_v4()),
            AuthContextVersion::new(3),
            PrincipalAuthEpoch::new(5),
        );
        let fixture = Self {
            db,
            uow,
            principal,
            sqlite_directory: None,
            lineage,
        };
        fixture.execute("INSERT INTO users (jid, username, xmpp_localpart, localpart_key, tenant_id, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?)", waddle_server::db_params![fixture.principal.bare_jid().to_string(), "romeo".to_string(), "romeo".to_string(), "romeo".to_string(), fixture.principal.bare_jid().domain().to_string(), chrono::Utc::now().to_rfc3339(), chrono::Utc::now().to_rfc3339()]).await;
        fixture.execute("INSERT INTO sessions (id, user_jid, token_hash, auth_context_id, auth_context_version, principal_auth_epoch, created_at, last_used_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)", waddle_server::db_params!["ingress-session".to_string(), fixture.principal.bare_jid().to_string(), "ingress-token".to_string(), fixture.principal.auth_context_id().as_uuid().to_string(), 3_i64, 5_i64, chrono::Utc::now().to_rfc3339(), chrono::Utc::now().to_rfc3339()]).await;
        fixture
    }

    pub async fn sqlite() -> Self {
        let directory = tempfile::tempdir().expect("SQLite fixture directory");
        let database_url = format!(
            "sqlite://{}?mode=rwc",
            directory.path().join("ingress.db").display()
        );
        let config = DatabaseConfig::new(database_url);
        let db = Database::from_config("ingress-test", &config)
            .await
            .expect("SQLite fixture database");
        let mut fixture = Self::initialize(db).await;
        fixture.sqlite_directory = Some(directory);
        fixture
    }

    /// Keep queued commands in one transaction for commit-outcome tests.
    /// The normal 10 ms admission budget can split the batch on a busy runner.
    #[cfg(feature = "test-support")]
    pub async fn single_batch() -> Self {
        use waddle_tenancy::tenant_db::{build_template, TenantDb, TenantDbOptions};
        use waddle_tenancy::tenant_schema::{TENANT_BASELINE_SQL, TENANT_SCHEMA_VERSION};

        let directory = tempfile::tempdir().expect("batch fixture directory");
        let path = directory.path().join("ingress.db");
        build_template(&path, TENANT_BASELINE_SQL, TENANT_SCHEMA_VERSION)
            .await
            .expect("tenant baseline");
        let options = TenantDbOptions::default()
            .with_expected_schema_version(TENANT_SCHEMA_VERSION)
            .with_group_commit_budget(std::time::Duration::MAX);
        let tenant = TenantDb::open(&path, options)
            .await
            .expect("batch database");
        let mut fixture = Self::initialize(Database::from_tenant_db("ingress-test", tenant)).await;
        fixture.sqlite_directory = Some(directory);
        fixture
    }

    /// Build the schema from the baseline, then open the stores whose
    /// constructors check their own tables. The baseline expects an empty
    /// schema, so it runs first.
    async fn initialize(db: Database) -> Self {
        waddle_server::inbox::DatabaseInboxStorage::from_database(db.clone())
            .await
            .expect("inbox schema");
        waddle_server::notification_activity::NotificationActivityStore::try_new(db.clone())
            .await
            .expect("activity schema");
        let lineage = LineageConfig {
            deployment_uuid: Some(lineage::DeploymentUuid(Uuid::new_v4())),
            action: None,
        };
        lineage::enroll(&db, &lineage)
            .await
            .expect("enroll lineage");
        Self::existing(db, lineage).await
    }

    pub fn submission(&self, origin: Option<&str>, body: &str) -> IngressSubmission {
        use waddle_server::ingress::{IngressPlan, RoomExecutionPath};
        let target: BareJid = "juliet@example.com".parse().expect("recipient");
        let mut message = Message::new(Some(Jid::from(target.clone())));
        message.from = Some("romeo@example.com/phone".parse().expect("sender resource"));
        message.type_ = MessageType::Chat;
        message.bodies.insert(Lang::new(), body.to_owned());
        if let Some(origin) = origin {
            waddle_xmpp_core::xep0359::add_origin_id(&mut message, origin);
        }
        let target = NormalizedTarget::Bare(target);
        let digest_input = DigestInput::from_parsed(
            &message,
            &DigestContext {
                target: target.clone(),
                server_authorities: vec![self.principal.bare_jid().clone()],
                stanza_lang: None,
            },
        )
        .expect("digest");
        IngressSubmission {
            sender: "romeo@example.com/phone".parse().expect("sender"),
            identity: IngressStreamIdentity::Ephemeral {
                principal: self.principal.clone(),
            },
            principal: waddle_server::ingress::IngressPrincipal::Authenticated(
                self.principal.clone(),
            ),
            target,
            plan: IngressPlan {
                failure: None,
                plan: Vec::new(),
                intents: Vec::new(),
                room_canonical_message: None,
                sanitized_message: message,
                error_reply: None,
                rejection: None,
                room_execution: RoomExecutionPath::None,
            },
            digest_input,
            connection_generation: waddle_xmpp::ingress::TransportGeneration::Connection(
                ConnectionGeneration::INITIAL,
            ),
        }
    }

    /// Execute `decision`'s effects against a fresh registry and return the
    /// first effect's outcome. Receipt recording must not fail.
    // This file is also included by path in modules that do not execute effects.
    #[allow(dead_code)]
    pub async fn first_effect_outcome(
        &self,
        decision: &waddle_server::ingress::IngressDecision,
    ) -> waddle_server::ingress::ExternalOutcome {
        self.first_effect_outcome_with(decision, None).await
    }

    /// [`Self::first_effect_outcome`] for effects that store offline custody
    /// in `pending`.
    // This file is also included by path in modules that do not execute effects.
    #[allow(dead_code)]
    pub async fn first_effect_outcome_with(
        &self,
        decision: &waddle_server::ingress::IngressDecision,
        pending: Option<
            &std::sync::Arc<dyn waddle_xmpp::pending_delivery::storage::PendingDeliveryStorage>,
        >,
    ) -> waddle_server::ingress::ExternalOutcome {
        let registry = waddle_xmpp::registry::ConnectionRegistry::new();
        let mut deps = waddle_server::ingress::Deps::new(&registry, "example.com");
        deps.pending_delivery_storage = pending;
        let report = waddle_server::ingress::execute::execute_effects(
            &self.uow,
            &self.db,
            decision,
            &waddle_server::ingress::ImmediateSink,
            &deps,
            std::time::Duration::from_secs(5),
        )
        .await;
        assert!(report.receipt_failures.is_empty());
        report.outcomes[0].1
    }

    pub async fn execute(&self, sql: &str, params: impl IntoParams) {
        self.db
            .guard()
            .await
            .expect("database guard")
            .execute(sql, params)
            .await
            .expect("fixture SQL");
    }

    pub async fn count(&self, table: &str) -> i64 {
        let conn = self.db.guard().await.expect("database guard");
        let mut rows = conn
            .query(&format!("SELECT COUNT(*) FROM {table}"), ())
            .await
            .expect("row count");
        rows.next()
            .await
            .expect("count row")
            .expect("count exists")
            .get(0)
            .expect("count integer")
    }

    /// Read one nullable text column from the first row of `sql`.
    pub async fn optional_text(&self, sql: &str) -> Option<String> {
        let conn = self.db.guard().await.expect("database guard");
        let mut rows = conn.query(sql, ()).await.expect("text query");
        rows.next()
            .await
            .expect("text row")
            .expect("row exists")
            .get::<Option<String>>(0)
            .expect("text column")
    }

    pub async fn authority(&self) -> waddle_server::ingress::IngressAuthority {
        waddle_server::ingress::IngressAuthority::try_new(
            Default::default(),
            self.db.clone(),
            self.lineage.clone(),
        )
        .await
        .expect("restarted authority")
    }

    /// The deployment the fixture's database is enrolled for: what another
    /// ingress authority on the same database names as its lineage.
    // The library's unit tests include this file
    // (`src/ingress/test_support.rs`) and never start a second authority;
    // only the host-grant revocation suites call it.
    #[allow(dead_code)]
    pub fn deployment_uuid(&self) -> Uuid {
        self.lineage
            .deployment_uuid
            .as_ref()
            .expect("the fixture enrolls a deployment")
            .0
    }

    pub async fn close(self) {
        drop(self.uow);
        drop(self.db);
        drop(self.sqlite_directory);
    }
}
