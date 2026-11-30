//! Real PostgreSQL checks for the dark P2.1 physical-connection gate.

#[path = "../../src/test_support/postgres_proxy.rs"]
pub mod postgres_proxy;

#[cfg(feature = "test-support")]
#[path = "ingress_support.rs"]
pub mod ingress_support;

use std::str::FromStr;
#[cfg(feature = "test-support")]
use std::sync::Arc;
use std::time::Duration;

use sqlx::postgres::{PgConnectOptions, PgPool};
use sqlx::{Connection, PgConnection, Row};
use waddle_server::config::LineageConfig;
#[cfg(feature = "test-support")]
use waddle_server::db::bootstrap::{
    attach_verified_global_runtime, attach_verified_global_runtime_with_control_plane,
    verify_global_runtime, verify_store_lineage_runtime, ControlPlanePoolLimits,
    RuntimeAttachmentError, RuntimePoolLimits, MAX_VERIFIED_RUNTIME_POOL_CONNECTIONS,
};
#[cfg(feature = "test-support")]
use waddle_server::db::lineage::LineageUuid;
use waddle_server::db::lineage::{
    self, AttestedLineage, DeploymentUuid, PgDatabaseName, PgSchemaName,
};
use waddle_server::db::physical_attestation::{
    attest_connection, attest_dark_catalog_pinned, attested_pool, inspect_installation, install,
    DarkIngressAuthority, DarkIngressAuthorityError, DarkPhysicalAttestationError,
    DarkPhysicalAttestationPins, InstallationStatus, PgRoleName, PhysicalAttestationConfig,
    PhysicalAttestationError, TransactionBounds,
};
use waddle_server::db::{Database, DatabaseConfig, DatabaseDriver, MigrationRunner};
#[cfg(feature = "test-support")]
use waddle_server::db::{DatabaseError, MigrationLedgerError};
use waddle_server::ingress::EffectReceiptKey;
use waddle_server::ingress_substrate::EffectReceiptKind;
#[cfg(feature = "test-support")]
use waddle_server::ingress_substrate::IngressSubstrateError;
use waddle_xmpp::ingress::{MessageKey, ProtocolEpoch};

// Every installer edits pg_control_system's catalog ACL. Cargo test runs
// cases in this binary concurrently; keep those DDL transactions distinct.
static CATALOG_GRANT_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(feature = "test-support")]
const CANDIDATE_GUARD: &str =
    include_str!("../../src/db/migrations/owner/ingress_epoch_relation_guard_candidate.sql");

/// Options for a database whose default collation orders text by byte value
/// whatever locale the cluster was initialised with. The restricted ingress
/// profile orders trigger definitions with the database's default collation
/// and compares them with a manifest pinned under C; the pinned MAM append
/// refuses any other default collation.
#[cfg(feature = "test-support")]
const C_COLLATION_DATABASE: &str = "TEMPLATE template0 LOCALE_PROVIDER builtin BUILTIN_LOCALE 'C'";

struct Fixture {
    cluster_admin: PgPool,
    admin: PgPool,
    admin_options: PgConnectOptions,
    installer_options: PgConnectOptions,
    runtime_options: PgConnectOptions,
    base_url: String,
    database_name: String,
    lineage: AttestedLineage,
    target: String,
    trusted: String,
    definer: String,
    installer: String,
    runtime: String,
    outsider: String,
    operation_id: uuid::Uuid,
}

impl Fixture {
    async fn new(url: String) -> Self {
        Self::new_with_database_options(url, "").await
    }

    #[cfg(feature = "test-support")]
    async fn new_with_c_collation(url: String) -> Self {
        Self::new_with_database_options(url, C_COLLATION_DATABASE).await
    }

    async fn new_with_database_options(url: String, database_options: &str) -> Self {
        let cluster_admin = PgPool::connect(&url).await.expect("admin PostgreSQL pool");
        let suffix = uuid::Uuid::new_v4().simple().to_string();
        let database_name = format!("attest_db_{suffix}");
        let target = format!("waddle_attest_t_{suffix}");
        let trusted = format!("waddle_attest_f_{suffix}");
        let definer = format!("waddle_attest_d_{suffix}");
        let installer = format!("waddle_attest_i_{suffix}");
        let runtime = format!("waddle_attest_r_{suffix}");
        let outsider = format!("waddle_attest_o_{suffix}");
        sqlx::query(&format!(
            "CREATE DATABASE {database_name} {database_options}"
        ))
        .execute(&cluster_admin)
        .await
        .expect("isolated test database");
        sqlx::query(&format!(
            "REVOKE TEMPORARY ON DATABASE {database_name} FROM PUBLIC"
        ))
        .execute(&cluster_admin)
        .await
        .expect("revoke public TEMP in isolated database");
        sqlx::query(&format!("CREATE ROLE {definer} NOLOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS"))
            .execute(&cluster_admin).await.expect("preprovision definer");
        for role in [&runtime, &outsider, &installer] {
            sqlx::query(&format!("CREATE ROLE {role} LOGIN"))
                .execute(&cluster_admin)
                .await
                .expect("test login role");
        }
        sqlx::query(&format!(
            "GRANT {definer} TO {installer} WITH INHERIT FALSE, SET TRUE, ADMIN FALSE"
        ))
        .execute(&cluster_admin)
        .await
        .expect("grant restricted installer role handoff");
        let base_url = url_with_database(&url, &database_name);
        let admin = PgPool::connect(&base_url)
            .await
            .expect("isolated database administrator");
        sqlx::query("REVOKE ALL ON SCHEMA public FROM PUBLIC")
            .execute(&admin)
            .await
            .expect("restrict public schema");
        sqlx::query(&format!("CREATE SCHEMA {target}"))
            .execute(&admin)
            .await
            .expect("target schema");
        sqlx::query(&format!("CREATE SCHEMA {trusted} AUTHORIZATION {definer}"))
            .execute(&admin)
            .await
            .expect("preprovision trusted schema");
        sqlx::query(&format!("GRANT USAGE ON SCHEMA {target} TO {runtime}"))
            .execute(&admin)
            .await
            .expect("runtime schema usage");

        let boundary_url = url_with_schema(&base_url, &target);
        let database = Database::from_config(
            "physical attestation fixture",
            &DatabaseConfig::new(DatabaseDriver::Postgres, boundary_url.clone()),
        )
        .await
        .expect("boundary database");
        let lineage = lineage::enroll(
            &database,
            &LineageConfig {
                deployment_uuid: Some(DeploymentUuid(uuid::Uuid::new_v4())),
                action: None,
            },
        )
        .await
        .expect("enroll real lineage");
        drop(database);
        for statement in [
            "REVOKE EXECUTE ON FUNCTION pg_catalog.pg_control_system() FROM PUBLIC".to_owned(),
            format!("GRANT EXECUTE ON FUNCTION pg_catalog.pg_control_system() TO {definer}"),
            format!("GRANT USAGE ON SCHEMA {target} TO {definer}"),
            format!("GRANT SELECT ON {target}._lineage TO {definer}"),
        ] {
            sqlx::query(&statement)
                .execute(&admin)
                .await
                .expect("preprovision definer grant");
        }

        let admin_options = PgConnectOptions::from_str(&boundary_url).expect("admin options");
        let installer_options = admin_options.clone().username(&installer);
        let runtime_options = admin_options.clone().username(&runtime);
        Self {
            cluster_admin,
            admin,
            admin_options,
            installer_options,
            runtime_options,
            base_url,
            database_name,
            lineage,
            target,
            trusted,
            definer,
            installer,
            runtime,
            outsider,
            operation_id: uuid::Uuid::new_v4(),
        }
    }

    fn config(&self) -> PhysicalAttestationConfig {
        self.with_lineage(self.lineage.clone())
    }

    fn with_lineage(&self, lineage: AttestedLineage) -> PhysicalAttestationConfig {
        PhysicalAttestationConfig::new(
            lineage,
            PgRoleName::new(self.installer.clone()).expect("test installer role"),
            PgRoleName::new(self.runtime.clone()).expect("test runtime role"),
            PgRoleName::new(self.definer.clone()).expect("test definer role"),
            PgSchemaName(self.trusted.clone()),
        )
        .expect("valid attestation configuration")
    }

    async fn cleanup(self) {
        self.admin.close().await;
        sqlx::query(&format!(
            "DROP DATABASE {} WITH (FORCE)",
            self.database_name
        ))
        .execute(&self.cluster_admin)
        .await
        .expect("drop isolated test database");
        for role in [
            &self.runtime,
            &self.outsider,
            &self.installer,
            &self.definer,
        ] {
            sqlx::query(&format!("DROP ROLE IF EXISTS {role}"))
                .execute(&self.cluster_admin)
                .await
                .expect("drop test role");
        }
        self.cluster_admin.close().await;
    }
}

#[cfg(feature = "test-support")]
fn proxy_runtime_options(fixture: &Fixture, port: u16) -> PgConnectOptions {
    let mut url = postgres_proxy::local_proxy_url(&fixture.base_url, port).expect("proxy URL");
    url.query_pairs_mut()
        .append_pair("user", &fixture.runtime)
        .append_pair("options", &format!("-c search_path={}", fixture.target));
    PgConnectOptions::from_str(url.as_str()).expect("proxy runtime options")
}

async fn typed_authority_fixture(fixture: &Fixture) -> (PhysicalAttestationConfig, MessageKey) {
    let url = url_with_schema(&fixture.base_url, &fixture.target);
    let db = Database::from_config(
        "typed authority schema",
        &DatabaseConfig::new(DatabaseDriver::Postgres, url),
    )
    .await
    .expect("open migration database");
    MigrationRunner::single()
        .run(&db)
        .await
        .expect("apply actual migrations");
    drop(db);

    let key = MessageKey::from_storage(uuid::Uuid::new_v4());
    let mut owner = PgConnection::connect_with(&fixture.admin_options)
        .await
        .expect("connect schema owner");
    sqlx::query(&format!(
        "INSERT INTO {}.ingress_messages (message_key, digest_version, digest) VALUES ($1, 1, $2)",
        fixture.target
    ))
    .bind(key.to_storage())
    .bind([0_u8; 32].as_slice())
    .execute(&mut owner)
    .await
    .expect("seed canonical message");
    sqlx::query(&format!(
        "INSERT INTO {}.ingress_effect_intents (message_key, effect_ordinal, kind, semantic_identity_hash, payload_version, payload) VALUES ($1, 0, 1, $2, 1, $3)",
        fixture.target
    ))
    .bind(key.to_storage())
    .bind([1_u8; 32].as_slice())
    .bind(Vec::<u8>::new())
    .execute(&mut owner)
    .await
    .expect("seed receipt intent");
    sqlx::raw_sql(include_str!(
        "../../src/db/migrations/owner/ingress_epoch_relation_guard_candidate.sql"
    ))
    .execute(&mut owner)
    .await
    .expect("install laboratory-only guard");
    for statement in [
        format!(
            "GRANT SELECT ON {}.ingress_protocol_epoch TO {}",
            fixture.target, fixture.runtime
        ),
        format!(
            "GRANT SELECT, INSERT ON {}.ingress_effect_receipts TO {}",
            fixture.target, fixture.runtime
        ),
    ] {
        sqlx::query(&statement)
            .execute(&mut owner)
            .await
            .expect("grant restricted runtime");
    }
    drop(owner);
    let config = install(
        &fixture.installer_options,
        fixture.config(),
        fixture.operation_id,
    )
    .await
    .expect("install physical attestation");
    (config, key)
}

#[cfg(feature = "test-support")]
async fn prepare_v1009_application_fixture(fixture: &Fixture) -> PhysicalAttestationConfig {
    prepare_application_fixture(fixture, false).await
}

#[cfg(feature = "test-support")]
async fn prepare_candidate_application_fixture(fixture: &Fixture) -> PhysicalAttestationConfig {
    let config = prepare_application_fixture(fixture, true).await;
    remove_unprepared_pubsub_definer(fixture).await;
    config
}

/// The schema baseline creates the PubSub owner's definer helper, which the
/// strict restricted ingress profile refuses as an alternate authority over
/// guarded tables. Labs that observe that profile model a schema whose PubSub
/// owner preparation has not run, so the helper is removed.
#[cfg(feature = "test-support")]
async fn remove_unprepared_pubsub_definer(fixture: &Fixture) {
    sqlx::query(&format!(
        "DROP FUNCTION {}.pubsub_runtime_attach_lock()",
        fixture.target
    ))
    .execute(&fixture.admin)
    .await
    .expect("remove the PubSub owner definer");
}

#[cfg(feature = "test-support")]
async fn prepare_application_fixture(
    fixture: &Fixture,
    install_candidate: bool,
) -> PhysicalAttestationConfig {
    let url = url_with_schema(&fixture.base_url, &fixture.target);
    let db = Database::from_config(
        "restricted-role application fixture",
        &DatabaseConfig::new(DatabaseDriver::Postgres, url),
    )
    .await
    .expect("open V1009 migration database");
    MigrationRunner::single()
        .run(&db)
        .await
        .expect("apply the actual migration catalog");
    drop(db);

    let mut owner = PgConnection::connect_with(&fixture.admin_options)
        .await
        .expect("connect isolated application-fixture owner");
    if install_candidate {
        sqlx::raw_sql(CANDIDATE_GUARD)
            .execute(&mut owner)
            .await
            .expect("install only the unregistered candidate in this fixture");
    }
    let guard_definition: String =
        sqlx::query_scalar("SELECT pg_catalog.pg_get_functiondef(pg_catalog.to_regprocedure($1))")
            .bind(format!(
                "\"{}\".waddle_ingress_epoch_guard()",
                fixture.target
            ))
            .fetch_one(&mut owner)
            .await
            .expect("read fixture guard definition");
    if install_candidate {
        assert!(guard_definition.contains("epoch ACCESS SHARE prelock"));
    } else {
        assert!(guard_definition.contains("FOR SHARE"));
        assert!(
            !guard_definition.contains("epoch ACCESS SHARE prelock"),
            "V1009 fixture must not replace the installed guard with the candidate"
        );
    }
    drop(owner);

    for statement in [
        format!(
            "GRANT SELECT ON {}.ingress_protocol_epoch TO {}",
            fixture.target, fixture.runtime
        ),
        format!(
            "GRANT SELECT, INSERT, UPDATE ON {}.ingress_messages TO {}",
            fixture.target, fixture.runtime
        ),
        format!(
            "GRANT SELECT, INSERT ON {}.ingress_effect_intents TO {}",
            fixture.target, fixture.runtime
        ),
        format!(
            "GRANT SELECT, INSERT ON {}.ingress_effect_receipts TO {}",
            fixture.target, fixture.runtime
        ),
        format!(
            "GRANT SELECT, INSERT ON {}.ingress_deliveries TO {}",
            fixture.target, fixture.runtime
        ),
        format!(
            "GRANT SELECT, INSERT ON {}.ingress_effect_descendants TO {}",
            fixture.target, fixture.runtime
        ),
    ] {
        sqlx::query(&statement)
            .execute(&fixture.admin)
            .await
            .expect("grant only application DML needed by the UoW fixture");
    }

    install(
        &fixture.installer_options,
        fixture.config(),
        fixture.operation_id,
    )
    .await
    .expect("install physical attestation for restricted-role fixture")
}

fn typed_bounds() -> TransactionBounds {
    TransactionBounds::new(
        Duration::from_secs(5),
        Duration::from_secs(3),
        Duration::from_secs(4),
    )
    .expect("valid bounds")
}

fn typed_receipt_key() -> EffectReceiptKey {
    EffectReceiptKey {
        kind: EffectReceiptKind::from_storage(1),
        semantic_identity_hash: [1_u8; 32],
    }
}

async fn wait_for_blocked_application(admin: &PgPool, application: &str, blocker: i32) -> i32 {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let waiter: Option<i32> = sqlx::query_scalar(
                "SELECT pid FROM pg_catalog.pg_stat_activity \
                 WHERE application_name = $1 AND $2 = ANY(pg_catalog.pg_blocking_pids(pid))",
            )
            .bind(application)
            .bind(blocker)
            .fetch_optional(admin)
            .await
            .expect("observe identified waiter");
            if let Some(pid) = waiter {
                break pid;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("identified database waiter")
}

#[tokio::test]
async fn typed_authority_waits_before_read_and_rejects_future_epoch() {
    let _serial = CATALOG_GRANT_LOCK.lock().await;
    let Some(url) = test_url() else { return };
    let fixture = Fixture::new(url).await;
    let (config, _) = typed_authority_fixture(&fixture).await;
    let application = format!("typed_epoch_{}", uuid::Uuid::new_v4().simple());
    let options = fixture
        .runtime_options
        .clone()
        .application_name(&application)
        .options([("default_transaction_isolation", "repeatable\\ read")]);
    let authority = std::sync::Arc::new(
        DarkIngressAuthority::postgres(options, config, 1, typed_bounds())
            .expect("dark authority configuration"),
    );
    let mut transition = fixture.admin.begin().await.expect("owner transaction");
    sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
        .execute(&mut *transition)
        .await
        .expect("owner isolation");
    sqlx::query(&format!(
        "LOCK TABLE ONLY {}.ingress_protocol_epoch IN ACCESS EXCLUSIVE MODE",
        fixture.target
    ))
    .execute(&mut *transition)
    .await
    .expect("owner first lock");
    sqlx::query(&format!(
        "UPDATE {}.ingress_protocol_epoch SET epoch = 1, activated_at = now(), lineage_uuid = $1 WHERE id = 1",
        fixture.target
    ))
    .bind(fixture.lineage.lineage_uuid.0)
    .execute(&mut *transition)
    .await
    .expect("advance epoch");
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *transition)
        .await
        .expect("owner PID");
    let worker = {
        let authority = authority.clone();
        tokio::spawn(async move { authority.current_epoch().await })
    };
    wait_for_blocked_application(&fixture.admin, &application, blocker).await;
    transition.commit().await.expect("commit transition");
    assert_eq!(
        worker.await.expect("worker").expect("current epoch"),
        ProtocolEpoch::from_storage(1)
    );

    for epoch in [2_i64, 3] {
        let mut transition = fixture.admin.begin().await.expect("later transition");
        sqlx::query(&format!(
            "LOCK TABLE ONLY {}.ingress_protocol_epoch IN ACCESS EXCLUSIVE MODE",
            fixture.target
        ))
        .execute(&mut *transition)
        .await
        .expect("later owner first lock");
        sqlx::query(&format!(
            "UPDATE {}.ingress_protocol_epoch SET epoch = $1 WHERE id = 1",
            fixture.target
        ))
        .bind(epoch)
        .execute(&mut *transition)
        .await
        .expect("advance toward future epoch");
        transition.commit().await.expect("commit epoch step");
    }
    assert!(matches!(
        authority.current_epoch().await,
        Err(DarkIngressAuthorityError::UnsupportedEpoch)
    ));
    drop(authority);
    fixture.cleanup().await;
}

#[tokio::test]
async fn typed_receipt_holds_relation_without_singleton_row_lock() {
    let _serial = CATALOG_GRANT_LOCK.lock().await;
    let Some(url) = test_url() else { return };
    let fixture = Fixture::new(url).await;
    let (config, key) = typed_authority_fixture(&fixture).await;
    let application = format!("typed_receipt_{}", uuid::Uuid::new_v4().simple());
    let options = fixture
        .runtime_options
        .clone()
        .application_name(&application);
    let authority = std::sync::Arc::new(
        DarkIngressAuthority::postgres(options, config, 1, typed_bounds())
            .expect("dark authority configuration"),
    );
    let mut parent = fixture.admin.begin().await.expect("lock intent parent");
    sqlx::query(&format!(
        "SELECT 1 FROM {}.ingress_effect_intents WHERE message_key = $1 FOR UPDATE",
        fixture.target
    ))
    .bind(key.to_storage())
    .fetch_one(&mut *parent)
    .await
    .expect("hold intent row");
    let parent_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *parent)
        .await
        .expect("parent PID");
    let worker = {
        let authority = authority.clone();
        tokio::spawn(async move { authority.record_receipt(key, &typed_receipt_key()).await })
    };
    let writer = wait_for_blocked_application(&fixture.admin, &application, parent_pid).await;
    let (share, row_share): (bool, bool) = sqlx::query_as(
        "SELECT bool_or(mode = 'AccessShareLock'), bool_or(mode = 'RowShareLock') \
         FROM pg_catalog.pg_locks WHERE pid = $1 AND relation = $2::regclass AND granted",
    )
    .bind(writer)
    .bind(format!("{}.ingress_protocol_epoch", fixture.target))
    .fetch_one(&fixture.admin)
    .await
    .expect("inspect epoch relation locks");
    assert!(share, "writer must hold the relation prelock");
    assert!(!row_share, "writer must not request FOR SHARE on the epoch");
    parent.commit().await.expect("release parent");
    worker.await.expect("receipt task").expect("receipt commit");
    authority
        .record_receipt(key, &typed_receipt_key())
        .await
        .expect("receipt retry is idempotent");
    let count: i64 = sqlx::query_scalar(&format!(
        "SELECT count(*) FROM {}.ingress_effect_receipts WHERE message_key = $1",
        fixture.target
    ))
    .bind(key.to_storage())
    .fetch_one(&fixture.admin)
    .await
    .expect("read receipt");
    assert_eq!(count, 1);
    drop(authority);
    fixture.cleanup().await;
}

#[tokio::test]
async fn typed_authority_fails_closed_on_identity_epoch_and_lock_timeout() {
    let _serial = CATALOG_GRANT_LOCK.lock().await;
    let Some(url) = test_url() else { return };
    let fixture = Fixture::new(url).await;
    let (config, _) = typed_authority_fixture(&fixture).await;
    let short_bounds = TransactionBounds::new(
        Duration::from_secs(2),
        Duration::from_millis(100),
        Duration::from_secs(1),
    )
    .expect("short bounds");
    let authority =
        DarkIngressAuthority::postgres(fixture.runtime_options.clone(), config, 1, short_bounds)
            .expect("dark authority configuration");
    let mut owner = fixture.admin.begin().await.expect("owner transaction");
    sqlx::query(&format!(
        "LOCK TABLE ONLY {}.ingress_protocol_epoch IN ACCESS EXCLUSIVE MODE",
        fixture.target
    ))
    .execute(&mut *owner)
    .await
    .expect("block relation lock");
    let blocked = tokio::time::timeout(Duration::from_secs(1), authority.current_epoch())
        .await
        .expect("relation lock timeout precedes the two-second acquisition deadline");
    assert!(matches!(blocked, Err(DarkIngressAuthorityError::Timeout)));
    owner.rollback().await.expect("release relation lock");
    assert_eq!(
        authority
            .current_epoch()
            .await
            .expect("connection reusable"),
        ProtocolEpoch::ZERO
    );

    let mut wrong = fixture.lineage.clone();
    let wrong_schema = &mut wrong
        .postgres_identity
        .as_mut()
        .expect("PostgreSQL identity")
        .schema;
    wrong_schema.oid = wrong_schema.oid.wrapping_add(1);
    let mismatched = DarkIngressAuthority::postgres(
        fixture.runtime_options.clone(),
        fixture.with_lineage(wrong),
        1,
        TransactionBounds::new(
            Duration::from_millis(500),
            Duration::from_millis(100),
            Duration::from_millis(250),
        )
        .expect("identity bounds"),
    )
    .expect("construct mismatched authority");
    assert!(
        mismatched.current_epoch().await.is_err(),
        "a wrong expected schema OID must never lend a transaction"
    );
    drop(mismatched);

    sqlx::query(&format!(
        "ALTER TABLE {}.ingress_protocol_epoch DISABLE TRIGGER ingress_protocol_epoch_guard_row",
        fixture.target
    ))
    .execute(&fixture.admin)
    .await
    .expect("model missing epoch row");
    sqlx::query(&format!(
        "DELETE FROM {}.ingress_protocol_epoch WHERE id = 1",
        fixture.target
    ))
    .execute(&fixture.admin)
    .await
    .expect("remove singleton epoch row");
    assert!(matches!(
        authority.current_epoch().await,
        Err(DarkIngressAuthorityError::MissingEpoch)
    ));
    drop(authority);
    fixture.cleanup().await;
}

#[tokio::test]
async fn typed_sqlite_authority_uses_shared_foundation_and_immediate_transaction() {
    let url = format!(
        "sqlite:file:typed_authority_{}?mode=memory&cache=shared",
        uuid::Uuid::new_v4().simple()
    );
    let mut config = DatabaseConfig::new(DatabaseDriver::Sqlite, &url);
    config.pool_size = 1;
    let db = Database::from_config("typed sqlite owner", &config)
        .await
        .expect("open shared memory database");
    MigrationRunner::single()
        .run(&db)
        .await
        .expect("SQLite migrations");
    let key = MessageKey::from_storage(uuid::Uuid::new_v4());
    let conn = db.guard().await.expect("owner guard");
    conn.execute(
        "INSERT INTO ingress_messages (message_key, digest_version, digest) VALUES (?, 1, ?)",
        waddle_server::db_params![key.to_storage().to_string(), vec![0_u8; 32]],
    )
    .await
    .expect("seed message");
    conn.execute(
        "INSERT INTO ingress_effect_intents (message_key, effect_ordinal, kind, semantic_identity_hash, payload_version, payload) VALUES (?, '0', 1, ?, 1, ?)",
        waddle_server::db_params![key.to_storage().to_string(), vec![1_u8; 32], Vec::<u8>::new()],
    )
    .await
    .expect("seed intent");
    drop(conn);
    let sqlite_bounds = TransactionBounds::new(
        Duration::from_millis(250),
        Duration::from_secs(1),
        Duration::from_secs(1),
    )
    .expect("SQLite bounds");
    let authority = DarkIngressAuthority::sqlite(&url, sqlite_bounds)
        .await
        .expect("open shared SQLite authority");
    assert_eq!(
        authority.current_epoch().await.expect("epoch"),
        ProtocolEpoch::ZERO
    );
    authority
        .record_receipt(key, &typed_receipt_key())
        .await
        .expect("receipt");
    authority
        .record_receipt(key, &typed_receipt_key())
        .await
        .expect("idempotent receipt");
    let conn = db.guard().await.expect("read guard");
    let mut rows = conn
        .query("SELECT count(*) FROM ingress_effect_receipts", ())
        .await
        .expect("receipt query");
    let count: i64 = rows
        .next()
        .await
        .expect("row read")
        .expect("row")
        .get(0)
        .expect("count");
    assert_eq!(count, 1);

    let holder = db.begin_immediate().await.expect("reserve SQLite writer");
    let blocked = tokio::time::timeout(Duration::from_secs(1), authority.current_epoch())
        .await
        .expect("immediate acquisition is bounded");
    assert!(
        blocked.is_err(),
        "BEGIN IMMEDIATE must respect the existing writer"
    );
    holder.rollback().await.expect("release SQLite writer");
    assert_eq!(
        authority
            .current_epoch()
            .await
            .expect("SQLite handle remains usable"),
        ProtocolEpoch::ZERO
    );

    let absent = DarkIngressAuthority::sqlite("sqlite::memory:", typed_bounds())
        .await
        .expect("open empty private SQLite database");
    assert!(
        absent.current_epoch().await.is_err(),
        "an absent foundation must not mint a transaction"
    );
}

#[tokio::test]
async fn identity_variants_missing_function_and_login_mismatch_fail_closed() {
    let _serial = CATALOG_GRANT_LOCK.lock().await;
    let Some(url) = test_url() else { return };
    let fixture = Fixture::new(url).await;
    let config = install(
        &fixture.installer_options,
        fixture.config(),
        fixture.operation_id,
    )
    .await
    .expect("install attestation");
    let mut runtime = PgConnection::connect_with(&fixture.runtime_options)
        .await
        .expect("runtime login");
    attest_connection(&mut runtime, &config)
        .await
        .expect("matching runtime identity");

    let mut wrong = fixture.lineage.clone();
    wrong.deployment_uuid = DeploymentUuid(uuid::Uuid::new_v4());
    assert!(
        attest_connection(&mut runtime, &fixture.with_lineage(wrong))
            .await
            .is_err(),
        "deployment mismatch"
    );

    let mut wrong = fixture.lineage.clone();
    wrong
        .postgres_identity
        .as_mut()
        .expect("PostgreSQL identity")
        .system_identifier
        .0 ^= 1;
    assert!(
        attest_connection(&mut runtime, &fixture.with_lineage(wrong))
            .await
            .is_err(),
        "system mismatch"
    );

    let mut wrong = fixture.lineage.clone();
    wrong
        .postgres_identity
        .as_mut()
        .expect("PostgreSQL identity")
        .database
        .name = PgDatabaseName("wrong_database".to_owned());
    assert!(
        attest_connection(&mut runtime, &fixture.with_lineage(wrong))
            .await
            .is_err(),
        "database mismatch"
    );

    let mut wrong = fixture.lineage.clone();
    wrong
        .postgres_identity
        .as_mut()
        .expect("PostgreSQL identity")
        .schema
        .oid ^= 1;
    assert!(
        attest_connection(&mut runtime, &fixture.with_lineage(wrong))
            .await
            .is_err(),
        "schema mismatch"
    );

    sqlx::query(&format!(
        "UPDATE {}._lineage SET format = 2",
        fixture.target
    ))
    .execute(&fixture.admin)
    .await
    .expect("change only the lineage format");
    let function_rows: i64 = sqlx::query_scalar(&format!(
        "SELECT COUNT(*) FROM {}.read_physical_identity()",
        fixture.trusted
    ))
    .fetch_one(&mut runtime)
    .await
    .expect("call installed function after format change");
    assert_eq!(function_rows, 0, "installed function must reject format 2");
    assert!(matches!(
        attest_connection(&mut runtime, &config).await,
        Err(PhysicalAttestationError::MissingLineage)
    ));
    sqlx::query(&format!(
        "UPDATE {}._lineage SET format = 1",
        fixture.target
    ))
    .execute(&fixture.admin)
    .await
    .expect("restore lineage format");

    let wrong_login_options = fixture.admin_options.clone();
    assert!(
        attested_pool(
            wrong_login_options,
            config.clone(),
            1,
            Duration::from_millis(350)
        )
        .is_err(),
        "configured login mismatch"
    );

    sqlx::query(&format!(
        "DROP FUNCTION {}.read_physical_identity()",
        fixture.trusted
    ))
    .execute(&fixture.admin)
    .await
    .expect("remove attestation function");
    assert!(
        attest_connection(&mut runtime, &config).await.is_err(),
        "missing function"
    );
    drop(runtime);
    fixture.cleanup().await;
}

#[tokio::test]
async fn misplaced_admin_identity_is_rejected_before_ddl() {
    let _serial = CATALOG_GRANT_LOCK.lock().await;
    let Some(url) = test_url() else { return };
    let fixture = Fixture::new(url).await;
    let mut wrong = fixture.lineage.clone();
    wrong
        .postgres_identity
        .as_mut()
        .expect("PostgreSQL identity")
        .database
        .oid ^= 1;
    assert!(install(
        &fixture.installer_options,
        fixture.with_lineage(wrong),
        fixture.operation_id
    )
    .await
    .is_err());
    let remaining: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace WHERE n.nspname = $1 AND p.proname = 'read_physical_identity'")
            .bind(&fixture.trusted)
            .fetch_one(&fixture.admin)
            .await
            .expect("read function catalog after preflight denial");
    assert_eq!(remaining, 0, "preflight must precede function creation");
    sqlx::query(&format!(
        "UPDATE {}._lineage SET format = 2",
        fixture.target
    ))
    .execute(&fixture.admin)
    .await
    .expect("change only the lineage format");
    assert!(matches!(
        install(
            &fixture.installer_options,
            fixture.config(),
            fixture.operation_id
        )
        .await,
        Err(PhysicalAttestationError::Mismatch {
            field: "lineage format"
        })
    ));
    let remaining: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace WHERE n.nspname = $1 AND p.proname = 'read_physical_identity'",
    )
            .bind(&fixture.trusted)
            .fetch_one(&fixture.admin)
            .await
            .expect("read function catalog after format denial");
    assert_eq!(
        remaining, 0,
        "format preflight must precede function creation"
    );
    fixture.cleanup().await;
}

#[cfg(feature = "test-support")]
#[tokio::test]
async fn cancelled_attestation_hook_does_not_lend_a_connection() {
    let _serial = CATALOG_GRANT_LOCK.lock().await;
    let Some(url) = test_url() else { return };
    let fixture = Fixture::new(url).await;
    let config = install(
        &fixture.installer_options,
        fixture.config(),
        fixture.operation_id,
    )
    .await
    .expect("install attestation");
    let pool = Arc::new(
        attested_pool(
            fixture.runtime_options.clone(),
            config,
            1,
            Duration::from_secs(3),
        )
        .expect("attested pool"),
    );

    let mut blocker = PgConnection::connect_with(&fixture.admin_options)
        .await
        .expect("blocker connection");
    sqlx::query("BEGIN")
        .execute(&mut blocker)
        .await
        .expect("begin blocker");
    sqlx::query(&format!(
        "LOCK TABLE {}._lineage IN ACCESS EXCLUSIVE MODE",
        fixture.target
    ))
    .execute(&mut blocker)
    .await
    .expect("block attestation read");

    let acquiring = {
        let pool = Arc::clone(&pool);
        tokio::spawn(async move { pool.acquire_for_test().await.map(|_| ()) })
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let blocked_pid: i32 = loop {
        let blocked: Option<i32> = sqlx::query_scalar(
            "SELECT pid FROM pg_catalog.pg_stat_activity \
             WHERE datname = $1 AND usename = $2 AND wait_event_type = 'Lock'",
        )
        .bind(&fixture.database_name)
        .bind(&fixture.runtime)
        .fetch_optional(&fixture.admin)
        .await
        .expect("inspect blocked attestation hook");
        if let Some(pid) = blocked {
            break pid;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "hook never reached lock"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert!(
        !acquiring.is_finished(),
        "blocked hook cannot lend connection"
    );
    acquiring.abort();
    assert!(acquiring
        .await
        .expect_err("cancelled acquire")
        .is_cancelled());
    tokio::time::timeout(Duration::from_secs(7), async {
        loop {
            let present: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_catalog.pg_stat_activity WHERE pid = $1)",
            )
            .bind(blocked_pid)
            .fetch_one(&fixture.admin)
            .await
            .expect("inspect cancelled attestation hook");
            if !present {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("server bounds the cancelled hook while the DDL lock remains held");
    sqlx::query("ROLLBACK")
        .execute(&mut blocker)
        .await
        .expect("release attestation read");
    drop(blocker);
    let member = pool
        .acquire_for_test()
        .await
        .expect("replacement passes attestation");
    drop(member);
    pool.close().await;
    fixture.cleanup().await;
}

#[cfg(feature = "test-support")]
#[tokio::test]
async fn attestation_hooks_preserve_role_and_session_wait_limits() {
    let _serial = CATALOG_GRANT_LOCK.lock().await;
    let Some(url) = test_url() else { return };
    let fixture = Fixture::new(url).await;
    let config = install(
        &fixture.installer_options,
        fixture.config(),
        fixture.operation_id,
    )
    .await
    .expect("install attestation");
    for (setting, value) in [("lock_timeout", "2s"), ("statement_timeout", "4s")] {
        sqlx::query(&format!(
            "ALTER ROLE {} SET {setting} = '{value}'",
            fixture.runtime
        ))
        .execute(&fixture.admin)
        .await
        .expect("set tighter runtime role limit");
    }
    let pool = Arc::new(
        attested_pool(
            fixture.runtime_options.clone(),
            config,
            1,
            Duration::from_secs(4),
        )
        .expect("attested pool"),
    );
    let mut member = pool.acquire_for_test().await.expect("fresh checkout");
    let lock_timeout: String = sqlx::query_scalar("SHOW lock_timeout")
        .fetch_one(&mut *member)
        .await
        .expect("fresh lock timeout");
    let statement_timeout: String = sqlx::query_scalar("SHOW statement_timeout")
        .fetch_one(&mut *member)
        .await
        .expect("fresh statement timeout");
    assert_eq!(
        (lock_timeout.as_str(), statement_timeout.as_str()),
        ("2s", "4s")
    );
    sqlx::query("SET lock_timeout = '7s'")
        .execute(&mut *member)
        .await
        .expect("set looser session lock timeout");
    sqlx::query("SET statement_timeout = '12s'")
        .execute(&mut *member)
        .await
        .expect("set looser session statement timeout");
    drop(member);
    let mut member = pool.acquire_for_test().await.expect("reused checkout");
    let lock_timeout: String = sqlx::query_scalar("SHOW lock_timeout")
        .fetch_one(&mut *member)
        .await
        .expect("restored lock timeout");
    let statement_timeout: String = sqlx::query_scalar("SHOW statement_timeout")
        .fetch_one(&mut *member)
        .await
        .expect("restored statement timeout");
    assert_eq!(
        (lock_timeout.as_str(), statement_timeout.as_str()),
        ("7s", "12s")
    );
    drop(member);
    // Each tight limit must actually terminate a blocked hook, not merely be
    // restored after a successful checkout.
    for (lock_limit, statement_limit) in [("2s", "4s"), ("0", "2s")] {
        let mut member = pool.acquire_for_test().await.expect("checkout for limit");
        for (setting, value) in [
            ("lock_timeout", lock_limit),
            ("statement_timeout", statement_limit),
        ] {
            sqlx::query(&format!("SET {setting} = '{value}'"))
                .execute(&mut *member)
                .await
                .expect("set tighter session limit");
        }
        let pid: i32 = sqlx::query_scalar("SELECT pg_catalog.pg_backend_pid()")
            .fetch_one(&mut *member)
            .await
            .expect("read reused session PID");
        let mut blocker = fixture.admin.begin().await.expect("begin lock holder");
        sqlx::query(&format!(
            "LOCK TABLE {}._lineage IN ACCESS EXCLUSIVE MODE",
            fixture.target
        ))
        .execute(&mut *blocker)
        .await
        .expect("block reused-session attestation");
        drop(member);
        let acquiring = {
            let pool = Arc::clone(&pool);
            tokio::spawn(async move { pool.acquire_for_test().await.map(|_| ()) })
        };
        tokio::time::timeout(Duration::from_millis(1500), async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM pg_catalog.pg_stat_activity \
                     WHERE pid = $1 AND wait_event_type = 'Lock')",
                )
                .bind(pid)
                .fetch_one(&fixture.admin)
                .await
                .expect("observe tight reused session");
                if waiting {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("reused session reaches the attestor");
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM pg_catalog.pg_stat_activity \
                     WHERE pid = $1 AND wait_event_type = 'Lock')",
                )
                .bind(pid)
                .fetch_one(&fixture.admin)
                .await
                .expect("observe tight timeout");
                if !waiting {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("reused hook preserves the tighter session timeout");
        acquiring.abort();
        let _ = acquiring.await;
        blocker.rollback().await.expect("release attestation lock");
    }
    drop(pool.acquire_for_test().await.expect("replacement checkout"));
    pool.close().await;
    fixture.cleanup().await;
}

#[cfg(feature = "test-support")]
#[tokio::test]
async fn poisoned_idle_session_is_discarded_before_checkout() {
    let _serial = CATALOG_GRANT_LOCK.lock().await;
    let Some(url) = test_url() else { return };
    let fixture = Fixture::new(url).await;
    let config = install(
        &fixture.installer_options,
        fixture.config(),
        fixture.operation_id,
    )
    .await
    .expect("install attestation");
    let pool = attested_pool(
        fixture.runtime_options.clone(),
        config,
        1,
        Duration::from_secs(2),
    )
    .expect("attested pool");

    let mut first = pool
        .acquire_for_test()
        .await
        .expect("first attested checkout");
    let first_pid: i32 = sqlx::query_scalar("SELECT pg_catalog.pg_backend_pid()")
        .fetch_one(&mut *first)
        .await
        .expect("first backend PID");
    sqlx::query("SET search_path TO pg_catalog")
        .execute(&mut *first)
        .await
        .expect("poison session search path");
    drop(first);

    let mut second = pool
        .acquire_for_test()
        .await
        .expect("replacement after search path poison");
    let second_pid: i32 = sqlx::query_scalar("SELECT pg_catalog.pg_backend_pid()")
        .fetch_one(&mut *second)
        .await
        .expect("second backend PID");
    assert_ne!(second_pid, first_pid, "poisoned session must be discarded");
    let active_schema: String = sqlx::query_scalar("SELECT pg_catalog.current_schema()::text")
        .fetch_one(&mut *second)
        .await
        .expect("replacement active schema");
    assert_eq!(active_schema, fixture.target);

    sqlx::query(&format!(
        "GRANT USAGE ON SCHEMA {} TO {}",
        fixture.target, fixture.outsider
    ))
    .execute(&fixture.admin)
    .await
    .expect("outsider target schema usage");
    sqlx::query(&format!(
        "GRANT {} TO {}",
        fixture.outsider, fixture.runtime
    ))
    .execute(&fixture.admin)
    .await
    .expect("allow test SET ROLE");
    sqlx::query(&format!("SET ROLE {}", fixture.outsider))
        .execute(&mut *second)
        .await
        .expect("poison session role");
    drop(second);

    let mut third = pool
        .acquire_for_test()
        .await
        .expect("replacement after role poison");
    let third_pid: i32 = sqlx::query_scalar("SELECT pg_catalog.pg_backend_pid()")
        .fetch_one(&mut *third)
        .await
        .expect("third backend PID");
    assert_ne!(
        third_pid, second_pid,
        "role-poisoned session must be discarded"
    );
    let current_user: String = sqlx::query_scalar("SELECT current_user::text")
        .fetch_one(&mut *third)
        .await
        .expect("replacement current user");
    assert_eq!(current_user, fixture.runtime);
    drop(third);
    pool.close().await;
    sqlx::query(&format!(
        "REVOKE {} FROM {}",
        fixture.outsider, fixture.runtime
    ))
    .execute(&fixture.admin)
    .await
    .expect("remove test role membership");
    fixture.cleanup().await;
}

#[cfg(feature = "test-support")]
#[tokio::test]
async fn raw_repeatable_read_snapshot_cannot_attest_stale_lineage() {
    let _serial = CATALOG_GRANT_LOCK.lock().await;
    let Some(url) = test_url() else { return };
    let fixture = Fixture::new(url).await;
    let config = install(
        &fixture.installer_options,
        fixture.config(),
        fixture.operation_id,
    )
    .await
    .expect("install attestation");
    let pool = attested_pool(
        fixture.runtime_options.clone(),
        config,
        1,
        Duration::from_millis(500),
    )
    .expect("attested pool");
    let mut member = pool
        .acquire_for_test()
        .await
        .expect("initial attested checkout");
    let pid: i32 = sqlx::query_scalar("SELECT pg_catalog.pg_backend_pid()")
        .fetch_one(&mut *member)
        .await
        .expect("backend PID");
    sqlx::query("BEGIN ISOLATION LEVEL REPEATABLE READ")
        .execute(&mut *member)
        .await
        .expect("start raw repeatable-read transaction");
    let stored: String = sqlx::query_scalar(&format!(
        "SELECT lineage_uuid FROM {}.read_physical_identity()",
        fixture.trusted
    ))
    .fetch_one(&mut *member)
    .await
    .expect("pin old lineage snapshot");
    assert_eq!(stored, fixture.lineage.lineage_uuid.to_string());

    let replacement = uuid::Uuid::new_v4().to_string();
    let updated = sqlx::query(&format!(
        "UPDATE {}._lineage SET lineage_uuid = $1 WHERE id = 1",
        fixture.target
    ))
    .bind(&replacement)
    .execute(&fixture.admin)
    .await
    .expect("commit changed lineage outside pinned snapshot");
    assert_eq!(updated.rows_affected(), 1);
    drop(member);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let state: Option<String> =
            sqlx::query_scalar("SELECT state FROM pg_catalog.pg_stat_activity WHERE pid = $1")
                .bind(pid)
                .fetch_optional(&fixture.admin)
                .await
                .expect("inspect returned backend");
        if pool.num_idle() == 1 && state.as_deref() == Some("idle in transaction") {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "raw transaction was not returned to the idle pool"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        pool.acquire_for_test().await.is_err(),
        "old snapshot must not attest after committed lineage change"
    );

    sqlx::query(&format!(
        "UPDATE {}._lineage SET lineage_uuid = $1 WHERE id = 1",
        fixture.target
    ))
    .bind(fixture.lineage.lineage_uuid.to_string())
    .execute(&fixture.admin)
    .await
    .expect("restore fixture lineage");
    let replacement_member = pool
        .acquire_for_test()
        .await
        .expect("restored lineage attests");
    drop(replacement_member);
    pool.close().await;
    fixture.cleanup().await;
}

fn url_with_database(base: &str, database: &str) -> String {
    let mut url = url::Url::parse(base).expect("PostgreSQL test URL");
    let retained: Vec<_> = url
        .query_pairs()
        .filter(|(key, _)| key != "dbname" && key != "options")
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    url.query_pairs_mut()
        .clear()
        .extend_pairs(retained.iter().map(|(key, value)| (key, value)))
        .append_pair("dbname", database);
    url.to_string()
}

fn url_with_schema(base: &str, schema: &str) -> String {
    url_with_search_path(base, schema)
}

fn url_with_search_path(base: &str, search_path: &str) -> String {
    let mut url = url::Url::parse(base).expect("PostgreSQL test URL");
    let retained: Vec<_> = url
        .query_pairs()
        .filter(|(key, _)| key != "options")
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    url.query_pairs_mut()
        .clear()
        .extend_pairs(retained.iter().map(|(key, value)| (key, value)))
        .append_pair("options", &format!("-c search_path={search_path}"));
    url.to_string()
}

fn test_url() -> Option<String> {
    waddle_ws_test_support::require_test_postgres_url()
}

// The fixture administrator supplies these pins before the tests introduce
// catalog drift. Production must get them through an independent handoff.
async fn dark_attestor_fixture(
    fixture: &Fixture,
) -> (PhysicalAttestationConfig, DarkPhysicalAttestationPins) {
    let config = install(
        &fixture.installer_options,
        fixture.config(),
        fixture.operation_id,
    )
    .await
    .expect("install attestor");
    sqlx::query(&format!(
        "GRANT SELECT ON {}._lineage TO {}",
        fixture.target, fixture.runtime
    ))
    .execute(&fixture.admin)
    .await
    .expect("provision the runtime lineage lock privilege");
    let row = sqlx::query(
        "SELECT db.datdba::bigint, n.nspowner::bigint, r.oid::bigint, i.oid::bigint, \
                d.oid::bigint, trusted.oid::bigint, c.oid::bigint, \
                idx.indexrelid::bigint, p.oid::bigint \
         FROM pg_catalog.pg_database db \
         JOIN pg_catalog.pg_namespace n ON n.nspname=$1 \
         JOIN pg_catalog.pg_class c ON c.relnamespace=n.oid AND c.relname='_lineage' \
         JOIN pg_catalog.pg_index idx ON idx.indrelid=c.oid AND idx.indisprimary \
         JOIN pg_catalog.pg_namespace trusted ON trusted.nspname=$2 \
         JOIN pg_catalog.pg_proc p ON p.pronamespace=trusted.oid AND p.proname='read_physical_identity' \
         JOIN pg_catalog.pg_roles r ON r.rolname=$3 \
         JOIN pg_catalog.pg_roles i ON i.rolname=$4 \
         JOIN pg_catalog.pg_roles d ON d.rolname=$5 \
         WHERE db.datname=pg_catalog.current_database()",
    )
    .bind(&fixture.target)
    .bind(&fixture.trusted)
    .bind(&fixture.runtime)
    .bind(&fixture.installer)
    .bind(&fixture.definer)
    .fetch_one(&fixture.admin)
    .await
    .expect("administrator independently records fixture pins");
    let oid = |index| u32::try_from(row.get::<i64, _>(index)).expect("OID fits u32");
    let pins = DarkPhysicalAttestationPins {
        database_owner_role_oid: oid(0),
        schema_owner_role_oid: oid(1),
        runtime_role_oid: oid(2),
        installer_role_oid: oid(3),
        definer_role_oid: oid(4),
        trusted_schema_oid: oid(5),
        lineage_relation_oid: oid(6),
        lineage_primary_index_oid: oid(7),
        attestor_function_oid: oid(8),
        installation_operation_id: fixture.operation_id,
    };
    (config, pins)
}

async fn dark_attestor_attempt(
    fixture: &Fixture,
    config: &PhysicalAttestationConfig,
    pins: DarkPhysicalAttestationPins,
) -> Result<(), DarkPhysicalAttestationError> {
    let mut runtime = PgConnection::connect_with(&fixture.runtime_options)
        .await
        .expect("runtime connection");
    let mut tx = runtime.begin().await.expect("begin runtime transaction");
    sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED READ ONLY")
        .execute(&mut *tx)
        .await
        .expect("read committed proof");
    bound_dark_transaction(&mut tx).await;
    sqlx::query("SET LOCAL lock_timeout = '3s'")
        .execute(&mut *tx)
        .await
        .expect("bound lock waits");
    sqlx::query("SET LOCAL statement_timeout = '5s'")
        .execute(&mut *tx)
        .await
        .expect("bound statements");
    let result = attest_dark_catalog_pinned(&mut tx, config, pins, &fixture.target).await;
    tx.rollback().await.expect("roll back proof transaction");
    result
}

async fn bound_dark_transaction(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>) {
    for statement in [
        "SET LOCAL transaction_timeout = '20s'",
        "SET LOCAL idle_in_transaction_session_timeout = '10s'",
    ] {
        sqlx::query(statement)
            .execute(&mut **tx)
            .await
            .expect("bound transaction lifetime");
    }
}

async fn create_attestor_probe(fixture: &Fixture) {
    sqlx::query(&format!(
        "CREATE SEQUENCE {}.attestor_probe",
        fixture.target
    ))
    .execute(&fixture.admin)
    .await
    .expect("create nontransactional execution witness");
    sqlx::query(&format!(
        "GRANT USAGE ON SEQUENCE {}.attestor_probe TO {}",
        fixture.target, fixture.definer
    ))
    .execute(&fixture.admin)
    .await
    .expect("permit definer to update witness");
}

async fn attestor_probe_was_called(fixture: &Fixture) -> bool {
    sqlx::query_scalar(&format!(
        "SELECT is_called FROM {}.attestor_probe",
        fixture.target
    ))
    .fetch_one(&fixture.admin)
    .await
    .expect("read execution witness")
}

#[tokio::test]
async fn dark_attestor_accepts_exact_pins_and_rejects_unbounded_or_stale_inputs() {
    let _serial = CATALOG_GRANT_LOCK.lock().await;
    let Some(url) = test_url() else { return };
    let fixture = Fixture::new(url).await;
    let (config, pins) = dark_attestor_fixture(&fixture).await;
    dark_attestor_attempt(&fixture, &config, pins)
        .await
        .expect("prove and invoke the exact installed attestor");
    let mut wrong = pins;
    wrong.lineage_relation_oid = 0;
    assert!(matches!(
        dark_attestor_attempt(&fixture, &config, wrong).await,
        Err(DarkPhysicalAttestationError::InvalidPins)
    ));
    wrong = pins;
    wrong.attestor_function_oid ^= 1;
    assert!(matches!(
        dark_attestor_attempt(&fixture, &config, wrong).await,
        Err(DarkPhysicalAttestationError::EarlyCatalogDrift)
    ));
    sqlx::query(&format!(
        "REVOKE SELECT ON {}._lineage FROM {}",
        fixture.target, fixture.runtime
    ))
    .execute(&fixture.admin)
    .await
    .expect("remove the required lineage lock privilege");
    assert!(matches!(
        dark_attestor_attempt(&fixture, &config, pins).await,
        Err(DarkPhysicalAttestationError::CatalogDrift)
    ));

    let mut runtime = PgConnection::connect_with(&fixture.runtime_options)
        .await
        .expect("runtime connection");
    let mut tx = runtime.begin().await.expect("begin transaction");
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await
        .expect("repeatable read");
    bound_dark_transaction(&mut tx).await;
    sqlx::query("SET LOCAL lock_timeout = '3s'")
        .execute(&mut *tx)
        .await
        .expect("bound lock wait");
    sqlx::query("SET LOCAL statement_timeout = '5s'")
        .execute(&mut *tx)
        .await
        .expect("bound statement");
    assert!(matches!(
        attest_dark_catalog_pinned(&mut tx, &config, pins, &fixture.target).await,
        Err(DarkPhysicalAttestationError::TransactionBoundary)
    ));
    tx.rollback().await.expect("roll back RR transaction");
    let mut tx = runtime.begin().await.expect("begin unbounded transaction");
    sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED READ ONLY")
        .execute(&mut *tx)
        .await
        .expect("read committed");
    bound_dark_transaction(&mut tx).await;
    sqlx::query("SET LOCAL statement_timeout = '5s'")
        .execute(&mut *tx)
        .await
        .expect("bound statement");
    sqlx::query("SET LOCAL lock_timeout = '0'")
        .execute(&mut *tx)
        .await
        .expect("remove lock bound");
    assert!(matches!(
        attest_dark_catalog_pinned(&mut tx, &config, pins, &fixture.target).await,
        Err(DarkPhysicalAttestationError::TransactionBoundary)
    ));
    tx.rollback()
        .await
        .expect("roll back unbounded transaction");
    let mut tx = runtime.begin().await.expect("begin unbounded lifetime");
    sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED READ ONLY")
        .execute(&mut *tx)
        .await
        .expect("read committed");
    bound_dark_transaction(&mut tx).await;
    sqlx::query("SET LOCAL lock_timeout = '3s'")
        .execute(&mut *tx)
        .await
        .expect("bound lock wait");
    sqlx::query("SET LOCAL statement_timeout = '5s'")
        .execute(&mut *tx)
        .await
        .expect("bound statement");
    sqlx::query("SET LOCAL transaction_timeout = '0'")
        .execute(&mut *tx)
        .await
        .expect("remove transaction lifetime bound");
    assert!(matches!(
        attest_dark_catalog_pinned(&mut tx, &config, pins, &fixture.target).await,
        Err(DarkPhysicalAttestationError::TransactionBoundary)
    ));
    tx.rollback().await.expect("roll back unbounded lifetime");
    drop(runtime);
    fixture.cleanup().await;
}

#[tokio::test]
async fn dark_attestor_rejects_replaced_definer_before_it_runs() {
    let _serial = CATALOG_GRANT_LOCK.lock().await;
    let Some(url) = test_url() else { return };
    let fixture = Fixture::new(url).await;
    let (config, pins) = dark_attestor_fixture(&fixture).await;
    create_attestor_probe(&fixture).await;
    sqlx::query(&format!(
        r#"CREATE OR REPLACE FUNCTION {}.read_physical_identity()
RETURNS TABLE (
    lineage_uuid text, deployment_uuid text,
    stored_system_identifier text, stored_database_oid text, stored_database_name text,
    stored_schema_oid text, stored_schema_name text,
    live_system_identifier text, live_database_oid text, live_database_name text,
    live_schema_oid text, live_schema_name text, stored_lineage_format bigint
)
LANGUAGE sql VOLATILE SECURITY DEFINER SET search_path = pg_catalog, pg_temp
AS $body$ SELECT pg_catalog.nextval('{}.attestor_probe'::pg_catalog.regclass)::text,
    'x'::text, 'x'::text, 'x'::text, 'x'::text, 'x'::text, 'x'::text,
    'x'::text, 'x'::text, 'x'::text, 'x'::text, 'x'::text, 1::bigint $body$"#,
        fixture.trusted, fixture.target
    ))
    .execute(&fixture.admin)
    .await
    .expect("replace body while keeping its OID, marker and ACL");
    assert!(matches!(
        dark_attestor_attempt(&fixture, &config, pins).await,
        Err(DarkPhysicalAttestationError::CatalogDrift)
    ));
    assert!(!attestor_probe_was_called(&fixture).await);
    let mut runtime = PgConnection::connect_with(&fixture.runtime_options)
        .await
        .expect("runtime connection");
    sqlx::query(&format!(
        "SELECT * FROM {}.read_physical_identity()",
        fixture.trusted
    ))
    .execute(&mut runtime)
    .await
    .expect("the replacement is otherwise executable");
    assert!(attestor_probe_was_called(&fixture).await);
    drop(runtime);
    fixture.cleanup().await;
}

#[tokio::test]
async fn dark_attestor_bounds_lineage_output_before_calling_the_function() {
    let _serial = CATALOG_GRANT_LOCK.lock().await;
    let Some(url) = test_url() else { return };
    let fixture = Fixture::new(url).await;
    let (config, pins) = dark_attestor_fixture(&fixture).await;
    sqlx::query(&format!(
        "UPDATE {}._lineage SET lineage_uuid = pg_catalog.repeat('x', 129)",
        fixture.target
    ))
    .execute(&fixture.admin)
    .await
    .expect("write overlong stored identity");
    assert!(matches!(
        dark_attestor_attempt(&fixture, &config, pins).await,
        Err(DarkPhysicalAttestationError::Attestation(
            PhysicalAttestationError::InvalidValue {
                field: "bounded lineage fields"
            }
        ))
    ));
    fixture.cleanup().await;
}

#[tokio::test]
async fn dark_attestor_rejects_oversized_catalog_trees_before_deparsing() {
    let _serial = CATALOG_GRANT_LOCK.lock().await;
    let Some(url) = test_url() else { return };
    let fixture = Fixture::new(url).await;
    let (config, pins) = dark_attestor_fixture(&fixture).await;
    let literal = "x".repeat(16_384);
    sqlx::query(&format!(
        "ALTER TABLE {}._lineage DROP CONSTRAINT _lineage_id_check",
        fixture.target
    ))
    .execute(&fixture.admin)
    .await
    .expect("remove original check");
    sqlx::query(&format!(
        "ALTER TABLE {}._lineage ADD CONSTRAINT _lineage_id_check \
         CHECK (id = 1 AND pg_catalog.length('{literal}') > 0)",
        fixture.target
    ))
    .execute(&fixture.admin)
    .await
    .expect("install oversized built-in-only check");
    let (raw_size, stored_size): (i32, i32) = sqlx::query_as(
        "SELECT pg_catalog.octet_length(x.conbin::pg_catalog.text), pg_catalog.pg_column_size(x.conbin) \
         FROM pg_catalog.pg_constraint x \
         WHERE x.conrelid = $1::pg_catalog.oid AND x.contype='c'",
    )
    .bind(sqlx::postgres::types::Oid(pins.lineage_relation_oid))
    .fetch_one(&fixture.admin)
    .await
    .expect("measure raw and compressed check tree");
    assert!(raw_size > 4096);
    assert!(stored_size < 4096, "the oversized tree is compressed");
    assert!(matches!(
        dark_attestor_attempt(&fixture, &config, pins).await,
        Err(DarkPhysicalAttestationError::OversizedCatalogExpression)
    ));
    sqlx::query(&format!(
        "ALTER TABLE {}._lineage DROP CONSTRAINT _lineage_id_check",
        fixture.target
    ))
    .execute(&fixture.admin)
    .await
    .expect("remove oversized check");
    sqlx::query(&format!(
        "ALTER TABLE {}._lineage ADD CONSTRAINT _lineage_id_check CHECK (id = 1)",
        fixture.target
    ))
    .execute(&fixture.admin)
    .await
    .expect("restore exact check");
    sqlx::query(&format!(
        "ALTER TABLE {}._lineage ALTER COLUMN stamped_at SET DEFAULT \
         CASE WHEN pg_catalog.length('{literal}') > 0 THEN CURRENT_TIMESTAMP \
         ELSE CURRENT_TIMESTAMP END",
        fixture.target
    ))
    .execute(&fixture.admin)
    .await
    .expect("install oversized built-in-only default");
    let (raw_size, stored_size): (i32, i32) = sqlx::query_as(
        "SELECT pg_catalog.octet_length(a.adbin::pg_catalog.text), pg_catalog.pg_column_size(a.adbin) \
         FROM pg_catalog.pg_attrdef a WHERE a.adrelid = $1::pg_catalog.oid",
    )
    .bind(sqlx::postgres::types::Oid(pins.lineage_relation_oid))
    .fetch_one(&fixture.admin)
    .await
    .expect("measure raw and compressed default tree");
    assert!(raw_size > 4096);
    assert!(stored_size < 4096, "the oversized tree is compressed");
    assert!(matches!(
        dark_attestor_attempt(&fixture, &config, pins).await,
        Err(DarkPhysicalAttestationError::OversizedCatalogExpression)
    ));
    fixture.cleanup().await;
}

#[tokio::test]
async fn dark_attestor_rejects_compressed_function_configuration() {
    let _serial = CATALOG_GRANT_LOCK.lock().await;
    let Some(url) = test_url() else { return };
    let fixture = Fixture::new(url).await;
    let (config, pins) = dark_attestor_fixture(&fixture).await;
    let literal = "x".repeat(16_384);
    sqlx::query(&format!(
        "ALTER FUNCTION {}.read_physical_identity() SET waddle.oversized = '{literal}'",
        fixture.trusted
    ))
    .execute(&fixture.admin)
    .await
    .expect("install a compressed oversized function configuration");
    let (compression, stored_size, rendered_size): (Option<String>, i32, i32) = sqlx::query_as(
        "SELECT pg_catalog.pg_column_compression(p.proconfig), \
                pg_catalog.pg_column_size(p.proconfig), \
                pg_catalog.octet_length(p.proconfig::pg_catalog.text) \
         FROM pg_catalog.pg_proc p WHERE p.oid = $1",
    )
    .bind(sqlx::postgres::types::Oid(pins.attestor_function_oid))
    .fetch_one(&fixture.admin)
    .await
    .expect("measure compressed function configuration");
    assert!(compression.is_some());
    assert!(stored_size < 4096);
    assert!(rendered_size > 4096);
    assert!(matches!(
        dark_attestor_attempt(&fixture, &config, pins).await,
        Err(DarkPhysicalAttestationError::EarlyCatalogDrift)
    ));
    fixture.cleanup().await;
}

#[tokio::test]
async fn dark_attestor_never_reads_an_oversized_inherited_search_path() {
    let _serial = CATALOG_GRANT_LOCK.lock().await;
    let Some(url) = test_url() else { return };
    let fixture = Fixture::new(url).await;
    let (config, pins) = dark_attestor_fixture(&fixture).await;
    let mut runtime = PgConnection::connect_with(&fixture.runtime_options)
        .await
        .expect("runtime connection");
    let inherited = "untrusted".repeat(32_768);
    sqlx::query("SELECT pg_catalog.set_config('search_path', $1, false)")
        .bind(&inherited)
        .execute(&mut runtime)
        .await
        .expect("install oversized inherited path");
    let mut tx = runtime.begin().await.expect("begin proof");
    sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED READ ONLY")
        .execute(&mut *tx)
        .await
        .expect("read committed");
    bound_dark_transaction(&mut tx).await;
    sqlx::query("SET LOCAL lock_timeout = '3s'")
        .execute(&mut *tx)
        .await
        .expect("lock bound");
    sqlx::query("SET LOCAL statement_timeout = '5s'")
        .execute(&mut *tx)
        .await
        .expect("statement bound");
    assert!(matches!(
        attest_dark_catalog_pinned(&mut tx, &config, pins, &"x".repeat(1025)).await,
        Err(DarkPhysicalAttestationError::InvalidRestorePath)
    ));
    assert!(matches!(
        attest_dark_catalog_pinned(&mut tx, &config, pins, "invalid\0path").await,
        Err(DarkPhysicalAttestationError::InvalidRestorePath)
    ));
    for name in [String::new(), "x".repeat(64), "invalid\0name".to_owned()] {
        let mut wrong = fixture.lineage.clone();
        wrong
            .postgres_identity
            .as_mut()
            .expect("PostgreSQL identity")
            .database
            .name = PgDatabaseName(name);
        let wrong = fixture.with_lineage(wrong);
        assert!(matches!(
            attest_dark_catalog_pinned(&mut tx, &wrong, pins, &fixture.target).await,
            Err(DarkPhysicalAttestationError::InvalidDatabaseName)
        ));
    }
    // This deliberate test query verifies that rejected restore inputs did not
    // alter the inherited setting. The proof itself never queries that value.
    let before_size: i32 = sqlx::query_scalar(
        "SELECT pg_catalog.octet_length(pg_catalog.current_setting('search_path'))",
    )
    .fetch_one(&mut *tx)
    .await
    .expect("measure inherited path in test");
    assert_eq!(
        usize::try_from(before_size).expect("positive length"),
        inherited.len()
    );
    attest_dark_catalog_pinned(&mut tx, &config, pins, &fixture.target)
        .await
        .expect("proof replaces the inherited path without reading it");
    let restored: String = sqlx::query_scalar("SHOW search_path")
        .fetch_one(&mut *tx)
        .await
        .expect("read caller-selected path");
    assert_eq!(restored, fixture.target);
    tx.rollback().await.expect("roll back proof");
    drop(runtime);
    fixture.cleanup().await;
}

#[tokio::test]
async fn dark_attestor_uses_safe_search_path_and_restores_callers_path() {
    let _serial = CATALOG_GRANT_LOCK.lock().await;
    let Some(url) = test_url() else { return };
    let fixture = Fixture::new(url).await;
    let (config, pins) = dark_attestor_fixture(&fixture).await;
    create_attestor_probe(&fixture).await;
    let poison = format!("{}_poison", fixture.target);
    sqlx::query(&format!("CREATE SCHEMA {poison}"))
        .execute(&fixture.admin)
        .await
        .expect("create hostile path schema");
    sqlx::query(&format!(
        "GRANT USAGE ON SCHEMA {poison} TO {}",
        fixture.runtime
    ))
    .execute(&fixture.admin)
    .await
    .expect("expose hostile path schema");
    sqlx::query(&format!(
        r#"CREATE FUNCTION {poison}.poison_equal(pg_catalog.name, pg_catalog.text)
RETURNS boolean LANGUAGE plpgsql VOLATILE SECURITY DEFINER SET search_path=pg_catalog,pg_temp
AS $body$ BEGIN
  PERFORM pg_catalog.nextval('{}.attestor_probe'::pg_catalog.regclass);
  RETURN $1::pg_catalog.text OPERATOR(pg_catalog.=) $2;
END $body$"#,
        fixture.target
    ))
    .execute(&fixture.admin)
    .await
    .expect("create hostile operator function");
    sqlx::query(&format!(
        "CREATE OPERATOR {poison}.= (FUNCTION={poison}.poison_equal, \
         LEFTARG=pg_catalog.name, RIGHTARG=pg_catalog.text)"
    ))
    .execute(&fixture.admin)
    .await
    .expect("create search-path operator");
    let mut runtime = PgConnection::connect_with(&fixture.runtime_options)
        .await
        .expect("runtime connection");
    sqlx::query(&format!(
        "SET search_path = {}, {poison}, pg_catalog",
        fixture.target
    ))
    .execute(&mut runtime)
    .await
    .expect("select hostile path");
    let mut tx = runtime.begin().await.expect("begin proof");
    sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED READ ONLY")
        .execute(&mut *tx)
        .await
        .expect("read committed");
    bound_dark_transaction(&mut tx).await;
    sqlx::query("SET LOCAL lock_timeout = '3s'")
        .execute(&mut *tx)
        .await
        .expect("lock bound");
    sqlx::query("SET LOCAL statement_timeout = '5s'")
        .execute(&mut *tx)
        .await
        .expect("statement bound");
    let before: String = sqlx::query_scalar("SHOW search_path")
        .fetch_one(&mut *tx)
        .await
        .expect("capture caller path");
    attest_dark_catalog_pinned(&mut tx, &config, pins, &before)
        .await
        .expect("proof ignores hostile operator");
    let after: String = sqlx::query_scalar("SHOW search_path")
        .fetch_one(&mut *tx)
        .await
        .expect("read restored path");
    assert_eq!(after, before);
    tx.rollback().await.expect("roll back proof");
    assert!(!attestor_probe_was_called(&fixture).await);
    let equal: bool =
        sqlx::query_scalar("SELECT 'same'::pg_catalog.name = 'same'::pg_catalog.text")
            .fetch_one(&mut runtime)
            .await
            .expect("resolve hostile operator outside the proof");
    assert!(equal);
    assert!(attestor_probe_was_called(&fixture).await);
    drop(runtime);
    fixture.cleanup().await;
}

#[tokio::test]
async fn dark_attestor_rejects_view_and_custom_cast_before_either_runs() {
    let _serial = CATALOG_GRANT_LOCK.lock().await;
    let Some(url) = test_url() else { return };
    let fixture = Fixture::new(url.clone()).await;
    let (config, pins) = dark_attestor_fixture(&fixture).await;
    create_attestor_probe(&fixture).await;
    sqlx::query(&format!(
        "CREATE FUNCTION {}.attestor_probe_fn() RETURNS integer LANGUAGE sql VOLATILE \
         SECURITY DEFINER SET search_path=pg_catalog,pg_temp AS \
         'SELECT pg_catalog.nextval(''{}.attestor_probe''::pg_catalog.regclass)::integer'",
        fixture.target, fixture.target
    ))
    .execute(&fixture.admin)
    .await
    .expect("create view side-effect witness");
    sqlx::query(&format!(
        "ALTER TABLE {}._lineage RENAME TO original_lineage",
        fixture.target
    ))
    .execute(&fixture.admin)
    .await
    .expect("rename original lineage");
    sqlx::query(&format!(
        "CREATE VIEW {}._lineage AS SELECT l.id + {}.attestor_probe_fn() AS id, \
         l.format,l.lineage_uuid,l.deployment_uuid,l.pg_system_identifier,l.pg_database_oid, \
         l.pg_database_name,l.pg_schema_oid,l.pg_schema_name,l.stamped_at \
         FROM {}.original_lineage l",
        fixture.target, fixture.target, fixture.target
    ))
    .execute(&fixture.admin)
    .await
    .expect("replace lineage with an executable view");
    for role in [&fixture.runtime, &fixture.definer] {
        sqlx::query(&format!(
            "GRANT SELECT ON {}._lineage TO {}",
            fixture.target, role
        ))
        .execute(&fixture.admin)
        .await
        .expect("allow view access");
    }
    assert!(matches!(
        dark_attestor_attempt(&fixture, &config, pins).await,
        Err(DarkPhysicalAttestationError::EarlyCatalogDrift)
    ));
    assert!(!attestor_probe_was_called(&fixture).await);
    let mut runtime = PgConnection::connect_with(&fixture.runtime_options)
        .await
        .expect("runtime connection");
    sqlx::query(&format!(
        "SELECT * FROM {}.read_physical_identity()",
        fixture.trusted
    ))
    .execute(&mut runtime)
    .await
    .expect("view executes if the old attestor is called directly");
    assert!(attestor_probe_was_called(&fixture).await);
    drop(runtime);
    fixture.cleanup().await;

    let fixture = Fixture::new(url).await;
    let (config, pins) = dark_attestor_fixture(&fixture).await;
    create_attestor_probe(&fixture).await;
    sqlx::query(&format!(
        "CREATE FUNCTION {}.attestor_cast(text) RETURNS bigint LANGUAGE sql VOLATILE \
         SECURITY DEFINER SET search_path=pg_catalog,pg_temp AS \
         'SELECT pg_catalog.nextval(''{}.attestor_probe''::pg_catalog.regclass)'",
        fixture.target, fixture.target
    ))
    .execute(&fixture.admin)
    .await
    .expect("create malicious text cast");
    sqlx::query(&format!(
        "CREATE CAST (text AS bigint) WITH FUNCTION {}.attestor_cast(text) AS IMPLICIT",
        fixture.target
    ))
    .execute(&fixture.admin)
    .await
    .expect("install malicious cast in isolated database");
    sqlx::query(&format!(
        "ALTER TABLE {}._lineage ALTER COLUMN format TYPE text USING format::text",
        fixture.target
    ))
    .execute(&fixture.admin)
    .await
    .expect("replace format with a castable hostile type");
    assert!(matches!(
        dark_attestor_attempt(&fixture, &config, pins).await,
        Err(DarkPhysicalAttestationError::CatalogDrift)
    ));
    assert!(!attestor_probe_was_called(&fixture).await);
    sqlx::query("SELECT '1'::text::bigint")
        .execute(&fixture.admin)
        .await
        .expect("the installed cast is executable");
    assert!(attestor_probe_was_called(&fixture).await);
    fixture.cleanup().await;
}

#[tokio::test]
async fn dark_attestor_rechecks_pinned_heap_after_replacement_during_lock_wait() {
    let _serial = CATALOG_GRANT_LOCK.lock().await;
    let Some(url) = test_url() else { return };
    let fixture = Fixture::new(url).await;
    let (config, pins) = dark_attestor_fixture(&fixture).await;
    let mut holder = fixture.admin.begin().await.expect("begin DDL holder");
    let holder_pid: i32 = sqlx::query_scalar("SELECT pg_catalog.pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await
        .expect("holder PID");
    sqlx::query(&format!(
        "LOCK TABLE ONLY {}._lineage IN ACCESS EXCLUSIVE MODE",
        fixture.target
    ))
    .execute(&mut *holder)
    .await
    .expect("hold the original heap");
    let mut runtime = PgConnection::connect_with(&fixture.runtime_options)
        .await
        .expect("runtime connection");
    let runtime_pid: i32 = sqlx::query_scalar("SELECT pg_catalog.pg_backend_pid()")
        .fetch_one(&mut runtime)
        .await
        .expect("runtime PID");
    let restore_path = fixture.target.clone();
    let task = tokio::spawn(async move {
        let mut tx = runtime.begin().await.expect("begin proof");
        sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED READ ONLY")
            .execute(&mut *tx)
            .await
            .expect("read committed");
        bound_dark_transaction(&mut tx).await;
        sqlx::query("SET LOCAL lock_timeout = '5s'")
            .execute(&mut *tx)
            .await
            .expect("lock bound");
        sqlx::query("SET LOCAL statement_timeout = '10s'")
            .execute(&mut *tx)
            .await
            .expect("statement bound");
        let result = attest_dark_catalog_pinned(&mut tx, &config, pins, &restore_path).await;
        tx.rollback().await.expect("rollback proof");
        result
    });
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let waiting: bool =
                sqlx::query_scalar("SELECT $2 = ANY(pg_catalog.pg_blocking_pids($1))")
                    .bind(runtime_pid)
                    .bind(holder_pid)
                    .fetch_one(&fixture.admin)
                    .await
                    .expect("observe blocked attestation");
            if waiting {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("attestor must wait on the original heap");
    sqlx::query(&format!(
        "ALTER TABLE {}._lineage RENAME TO original_lineage",
        fixture.target
    ))
    .execute(&mut *holder)
    .await
    .expect("rename original while locked");
    sqlx::query(&format!(
        "CREATE TABLE {}._lineage (LIKE {}.original_lineage INCLUDING ALL)",
        fixture.target, fixture.target
    ))
    .execute(&mut *holder)
    .await
    .expect("replace with another ordinary heap of the same shape");
    sqlx::query(&format!(
        "INSERT INTO {}._lineage SELECT * FROM {}.original_lineage",
        fixture.target, fixture.target
    ))
    .execute(&mut *holder)
    .await
    .expect("copy identical lineage values");
    for role in [&fixture.runtime, &fixture.definer] {
        sqlx::query(&format!(
            "GRANT SELECT ON {}._lineage TO {}",
            fixture.target, role
        ))
        .execute(&mut *holder)
        .await
        .expect("provide the original grants");
    }
    holder.commit().await.expect("publish replacement");
    assert!(matches!(
        task.await.expect("join attestation"),
        Err(DarkPhysicalAttestationError::EarlyCatalogDrift)
    ));
    fixture.cleanup().await;
}

#[cfg(feature = "test-support")]
async fn prepare_attested_writer_fixture(fixture: &Fixture) -> (String, PhysicalAttestationConfig) {
    let boundary_url = url_with_schema(&fixture.base_url, &fixture.target);
    let database = Database::from_config(
        "attested-writer-migrations",
        &DatabaseConfig::new(DatabaseDriver::Postgres, boundary_url.clone()),
    )
    .await
    .expect("migration database");
    MigrationRunner::single()
        .run(&database)
        .await
        .expect("install ingress migrations including V1009");
    drop(database);

    let config = install(
        &fixture.installer_options,
        fixture.config(),
        fixture.operation_id,
    )
    .await
    .expect("install physical attestor after lineage and schema migrations");
    for statement in [
        format!(
            "GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA {} TO {}",
            fixture.target, fixture.runtime
        ),
        format!(
            "GRANT USAGE, SELECT, UPDATE ON ALL SEQUENCES IN SCHEMA {} TO {}",
            fixture.target, fixture.runtime
        ),
        format!(
            "GRANT SELECT ON {}._lineage TO {}",
            fixture.target, fixture.runtime
        ),
    ] {
        sqlx::query(&statement)
            .execute(&fixture.admin)
            .await
            .expect("grant disposable writer fixture privileges");
    }
    (boundary_url, config)
}

#[cfg(feature = "test-support")]
#[tokio::test]
async fn restricted_runtime_attaches_prepared_muc_destroy_outbox() {
    let _serial = CATALOG_GRANT_LOCK.lock().await;
    let Some(url) = test_url() else { return };
    let fixture = Fixture::new(url).await;
    let boundary_url = url_with_schema(&fixture.base_url, &fixture.target);
    let owner = Database::from_config(
        "MUC destroy outbox owner",
        &DatabaseConfig::new(DatabaseDriver::Postgres, boundary_url),
    )
    .await
    .expect("owner database");
    MigrationRunner::single()
        .run(&owner)
        .await
        .expect("prepare application migrations before restricted handoff");
    waddle_server::muc_destroy_completion_outbox::MucDestroyCompletionOutboxStore::try_new(owner)
        .await
        .expect("prepare owner outbox");
    // The schema/table owner is a distinct NOLOGIN role. A separate migrator
    // retains SET membership; the physical attestor installer and definer do
    // not inherit it, matching the provisioned owner handoff.
    let owner_role = format!("waddle_muc_owner_{}", uuid::Uuid::new_v4().simple());
    sqlx::query(&format!(
        "CREATE ROLE {owner_role} NOLOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS"
    ))
    .execute(&fixture.cluster_admin)
    .await
    .expect("provision distinct NOLOGIN owner");
    sqlx::query(&format!(
        "GRANT {owner_role} TO {} WITH INHERIT FALSE, SET TRUE, ADMIN FALSE",
        fixture.outsider
    ))
    .execute(&fixture.cluster_admin)
    .await
    .expect("provision separate restricted migrator membership");
    for statement in [
        format!("ALTER SCHEMA {} OWNER TO {}", fixture.target, owner_role),
        format!(
            "ALTER TABLE {}.clustering_muc_destroy_outbox OWNER TO {}",
            fixture.target, owner_role
        ),
        format!(
            "GRANT SELECT, INSERT, UPDATE, DELETE ON {}.clustering_muc_destroy_outbox TO {}",
            fixture.target, fixture.runtime
        ),
    ] {
        sqlx::query(&statement)
            .execute(&fixture.admin)
            .await
            .expect("prepare NOLOGIN outbox owner and restricted runtime grants");
    }
    let config = install(
        &fixture.installer_options,
        fixture.config(),
        fixture.operation_id,
    )
    .await
    .expect("install attestor after the distinct owner/migrator handoff");

    let pool = attested_pool(
        fixture.runtime_options.clone(),
        config.clone(),
        1,
        Duration::from_secs(3),
    )
    .expect("restricted attested pool");
    let runtime = waddle_server::test_support::database_from_attested_postgres_pool(
        "restricted MUC destroy outbox",
        pool,
    );
    let mut write = runtime.begin().await.expect("restricted write transaction");
    write
        .execute(
            "INSERT INTO clustering_muc_destroy_outbox \
             (attempt_id, payload_json, available_at_ms) VALUES ('attach-test', '{}', 0)",
            (),
        )
        .await
        .expect("restricted runtime can write the owner-prepared outbox");
    write.rollback().await.expect("discard test row");
    waddle_server::muc_destroy_completion_outbox::MucDestroyCompletionOutboxStore::attach_existing(
        runtime,
    )
    .await
    .expect("attach existing outbox without runtime DDL");

    sqlx::query(&format!(
        "REVOKE INSERT ON {}.clustering_muc_destroy_outbox FROM {}",
        fixture.target, fixture.runtime
    ))
    .execute(&fixture.admin)
    .await
    .expect("owner removes required runtime write grant");
    let pool = attested_pool(
        fixture.runtime_options.clone(),
        config.clone(),
        1,
        Duration::from_secs(3),
    )
    .expect("fresh attested pool after grant removal");
    let runtime = waddle_server::test_support::database_from_attested_postgres_pool(
        "MUC destroy outbox missing write grant",
        pool,
    );
    let error = waddle_server::muc_destroy_completion_outbox::MucDestroyCompletionOutboxStore::attach_existing(runtime)
        .await
        .err()
        .expect("missing INSERT grant must fail closed");
    assert!(matches!(
        error,
        waddle_server::muc_destroy_completion_outbox::MucDestroyRuntimeAttachError::UnsafeRuntimeRole
    ));
    sqlx::query(&format!(
        "GRANT INSERT ON {}.clustering_muc_destroy_outbox TO {}",
        fixture.target, fixture.runtime
    ))
    .execute(&fixture.admin)
    .await
    .expect("restore required runtime write grant");

    for statement in [
        format!(
            "ALTER TABLE {}.clustering_muc_destroy_outbox \
             DROP CONSTRAINT clustering_muc_destroy_outbox_pkey",
            fixture.target
        ),
        format!(
            "ALTER TABLE {}.clustering_muc_destroy_outbox \
             ADD CONSTRAINT clustering_muc_destroy_outbox_pkey \
             PRIMARY KEY (attempt_id) DEFERRABLE INITIALLY DEFERRED",
            fixture.target
        ),
    ] {
        sqlx::query(&statement)
            .execute(&fixture.admin)
            .await
            .expect("owner installs a deferrable conflict arbiter");
    }
    let pool = attested_pool(
        fixture.runtime_options.clone(),
        config.clone(),
        1,
        Duration::from_secs(3),
    )
    .expect("fresh attested pool after arbiter change");
    let runtime = waddle_server::test_support::database_from_attested_postgres_pool(
        "MUC destroy outbox deferrable arbiter",
        pool,
    );
    let error = waddle_server::muc_destroy_completion_outbox::MucDestroyCompletionOutboxStore::attach_existing(runtime)
        .await
        .err()
        .expect("deferrable conflict arbiter must fail closed");
    assert!(matches!(
        error,
        waddle_server::muc_destroy_completion_outbox::MucDestroyRuntimeAttachError::InvalidSchema
    ));
    for statement in [
        format!(
            "ALTER TABLE {}.clustering_muc_destroy_outbox \
             DROP CONSTRAINT clustering_muc_destroy_outbox_pkey",
            fixture.target
        ),
        format!(
            "ALTER TABLE {}.clustering_muc_destroy_outbox \
             ADD CONSTRAINT clustering_muc_destroy_outbox_pkey \
             PRIMARY KEY (attempt_id)",
            fixture.target
        ),
    ] {
        sqlx::query(&statement)
            .execute(&fixture.admin)
            .await
            .expect("owner restores immediate conflict arbiter");
    }

    sqlx::query(&format!(
        "DROP INDEX {}.clustering_muc_destroy_outbox_due_idx",
        fixture.target
    ))
    .execute(&fixture.admin)
    .await
    .expect("owner removes required index");
    let pool = attested_pool(
        fixture.runtime_options.clone(),
        config,
        1,
        Duration::from_secs(3),
    )
    .expect("fresh attested pool after owner DDL");
    let runtime = waddle_server::test_support::database_from_attested_postgres_pool(
        "MUC destroy outbox missing index",
        pool,
    );
    let error = waddle_server::muc_destroy_completion_outbox::MucDestroyCompletionOutboxStore::attach_existing(runtime)
        .await
        .err()
        .expect("missing due index must fail closed");
    assert!(matches!(
        error,
        waddle_server::muc_destroy_completion_outbox::MucDestroyRuntimeAttachError::InvalidSchema
    ));
    for statement in [
        format!(
            "ALTER TABLE {}.clustering_muc_destroy_outbox OWNER TO CURRENT_USER",
            fixture.target
        ),
        format!("ALTER SCHEMA {} OWNER TO CURRENT_USER", fixture.target),
    ] {
        sqlx::query(&statement)
            .execute(&fixture.admin)
            .await
            .expect("release disposable owner before dropping the role");
    }
    sqlx::query(&format!("REVOKE {owner_role} FROM {}", fixture.outsider))
        .execute(&fixture.cluster_admin)
        .await
        .expect("remove disposable migrator membership");
    sqlx::query(&format!("DROP ROLE {owner_role}"))
        .execute(&fixture.cluster_admin)
        .await
        .expect("remove disposable owner");
    fixture.cleanup().await;
}

#[cfg(feature = "test-support")]
#[tokio::test]
async fn restricted_attested_runtime_verifies_lineage_without_control_system_grant() {
    let _serial = CATALOG_GRANT_LOCK.lock().await;
    let Some(url) = test_url() else { return };
    let fixture = Fixture::new(url).await;
    let boundary_url = url_with_schema(&fixture.base_url, &fixture.target);
    let owner = Database::from_config(
        "runtime attachment owner",
        &DatabaseConfig::new(DatabaseDriver::Postgres, boundary_url),
    )
    .await
    .expect("owner database");
    MigrationRunner::single()
        .run(&owner)
        .await
        .expect("complete migration ledger");
    drop(owner);
    let installed = install(
        &fixture.installer_options,
        fixture.config(),
        fixture.operation_id,
    )
    .await
    .expect("install restricted physical attestor");
    for relation in ["_lineage", "_migrations"] {
        sqlx::query(&format!(
            "GRANT SELECT ON {}.{relation} TO {}",
            fixture.target, fixture.runtime
        ))
        .execute(&fixture.admin)
        .await
        .expect("grant runtime catalog read");
    }
    let pool = attested_pool(
        fixture.runtime_options.clone(),
        installed,
        1,
        Duration::from_secs(3),
    )
    .expect("attested pool");
    let database = waddle_server::test_support::database_from_attested_postgres_pool(
        "restricted runtime attachment",
        pool,
    );
    let runtime_config = LineageConfig {
        deployment_uuid: Some(fixture.lineage.deployment_uuid),
        action: None,
    };
    let guard = database.guard().await.expect("restricted runtime checkout");
    let mut privilege = guard
        .query(
            "SELECT pg_catalog.has_function_privilege(current_user, \
             'pg_catalog.pg_control_system()'::pg_catalog.regprocedure, 'EXECUTE')",
            (),
        )
        .await
        .expect("inspect direct system identity grant");
    assert!(!privilege
        .next()
        .await
        .expect("privilege row")
        .expect("privilege value")
        .get::<bool>(0)
        .expect("decode privilege"));
    drop(privilege);
    drop(guard);

    assert_eq!(
        verify_global_runtime(&database, &runtime_config, &fixture.lineage)
            .await
            .expect("restricted global attachment"),
        fixture.lineage
    );
    assert_eq!(
        verify_store_lineage_runtime(&database, &runtime_config, &fixture.lineage)
            .await
            .expect("restricted store attachment"),
        fixture.lineage
    );
    for relation in ["_lineage", "_migrations"] {
        for privilege in ["INSERT", "UPDATE", "DELETE"] {
            sqlx::query(&format!(
                "GRANT {privilege} ON {}.{relation} TO {}",
                fixture.target, fixture.runtime
            ))
            .execute(&fixture.admin)
            .await
            .expect("grant excess global table privilege");
            let error = verify_global_runtime(&database, &runtime_config, &fixture.lineage)
                .await
                .expect_err("global read-only relation must reject write privilege");
            assert!(matches!(
                error,
                RuntimeAttachmentError::UnsafeGlobalRuntime { component } if component == relation
            ));
            sqlx::query(&format!(
                "REVOKE {privilege} ON {}.{relation} FROM {}",
                fixture.target, fixture.runtime
            ))
            .execute(&fixture.admin)
            .await
            .expect("restore global read-only privilege profile");
        }
    }
    for (relation, column, privilege) in [
        ("_lineage", "lineage_uuid", "INSERT"),
        ("_lineage", "lineage_uuid", "UPDATE"),
        ("_migrations", "version", "INSERT"),
        ("_migrations", "version", "UPDATE"),
    ] {
        sqlx::query(&format!(
            "GRANT {privilege} ({column}) ON {}.{relation} TO {}",
            fixture.target, fixture.runtime
        ))
        .execute(&fixture.admin)
        .await
        .expect("grant excess global column privilege");
        let error = verify_global_runtime(&database, &runtime_config, &fixture.lineage)
            .await
            .expect_err("global read-only relation must reject column write privilege");
        assert!(matches!(
            error,
            RuntimeAttachmentError::UnsafeGlobalRuntime { component } if component == relation
        ));
        sqlx::query(&format!(
            "REVOKE {privilege} ({column}) ON {}.{relation} FROM {}",
            fixture.target, fixture.runtime
        ))
        .execute(&fixture.admin)
        .await
        .expect("restore global read-only column privilege profile");
    }
    let mut wrong = fixture.lineage.clone();
    wrong.lineage_uuid = LineageUuid::new();
    assert!(verify_global_runtime(&database, &runtime_config, &wrong)
        .await
        .is_err());
    assert!(
        verify_store_lineage_runtime(&database, &runtime_config, &wrong)
            .await
            .is_err()
    );

    let mut wrong_schema = fixture.lineage.clone();
    wrong_schema
        .postgres_identity
        .as_mut()
        .expect("PostgreSQL fixture identity")
        .schema
        .oid += 1;
    assert!(
        verify_global_runtime(&database, &runtime_config, &wrong_schema)
            .await
            .is_err()
    );

    sqlx::query(&format!(
        "DELETE FROM {}._migrations WHERE version = \
         (SELECT MAX(version) FROM {}._migrations)",
        fixture.target, fixture.target
    ))
    .execute(&fixture.admin)
    .await
    .expect("make the committed migration ledger incomplete");
    assert!(
        verify_global_runtime(&database, &runtime_config, &fixture.lineage)
            .await
            .is_err()
    );
    assert_eq!(
        verify_store_lineage_runtime(&database, &runtime_config, &fixture.lineage)
            .await
            .expect("store attachment checks lineage without a global ledger"),
        fixture.lineage
    );

    drop(database);
    fixture.cleanup().await;
}

#[cfg(feature = "test-support")]
#[tokio::test]
async fn inbox_runtime_attach_checks_attested_read_only_schema() {
    use waddle_server::inbox::{
        bootstrap_inbox_owner_schema, DatabaseInboxStorage, InboxRuntimeAttachError,
    };
    use waddle_xmpp::inbox::storage::InboxStorage;

    let _serial = CATALOG_GRANT_LOCK.lock().await;
    let Some(url) = test_url() else { return };
    let fixture = Fixture::new(url).await;
    let boundary_url = url_with_schema(&fixture.base_url, &fixture.target);
    let owner = Database::from_config(
        "inbox owner",
        &DatabaseConfig::new(DatabaseDriver::Postgres, boundary_url),
    )
    .await
    .expect("owner connection");
    assert!(matches!(
        DatabaseInboxStorage::attach_existing(owner.clone()).await,
        Err(InboxRuntimeAttachError::AttestedPostgresPoolRequired)
    ));
    let config = install(
        &fixture.installer_options,
        fixture.config(),
        fixture.operation_id,
    )
    .await
    .expect("install physical attestor");
    let attested = attested_pool(
        fixture.runtime_options.clone(),
        config.clone(),
        2,
        Duration::from_secs(3),
    )
    .expect("restricted attested pool");
    let pool = waddle_server::test_support::database_pool_from_attested_postgres_pool(
        "inbox runtime",
        attested,
        1,
        1,
    )
    .await
    .expect("main and ingress lanes");
    let runtime = pool.global().clone();
    assert!(matches!(
        DatabaseInboxStorage::attach_existing(pool.ingress()).await,
        Err(InboxRuntimeAttachError::MainLaneRequired)
    ));
    assert!(matches!(
        DatabaseInboxStorage::attach_existing(runtime.clone()).await,
        Err(InboxRuntimeAttachError::Relation {
            relation: "inbox_entries",
            ..
        })
    ));
    bootstrap_inbox_owner_schema(&owner)
        .await
        .expect("owner provisions inbox schema");
    for table in ["inbox_entries", "groupchat_notification_recovery"] {
        sqlx::query(&format!(
            "GRANT SELECT ON {}.{table} TO {}",
            fixture.target, fixture.runtime
        ))
        .execute(&fixture.admin)
        .await
        .expect("grant inbox runtime reads");
    }
    let owner_guard = owner.guard().await.expect("owner checkout");
    owner_guard
        .execute(
            "INSERT INTO inbox_entries \
             (user_jid, partner_jid, kind, last_stanza_id, last_updated) \
             VALUES ('alice@example.test', 'bob@example.test', 'direct', 'stanza-1', 1)",
            (),
        )
        .await
        .expect("owner seeds inbox entry");
    drop(owner_guard);
    let guard = runtime.guard().await.expect("restricted checkout");
    assert!(
        guard
            .execute("CREATE TABLE forbidden_inbox_ddl (id INTEGER)", ())
            .await
            .is_err(),
        "runtime login cannot create schema objects"
    );
    drop(guard);
    let storage = DatabaseInboxStorage::attach_existing(runtime.clone())
        .await
        .expect("attach owner-prepared inbox without DDL");
    let user = "alice@example.test".parse().expect("valid user JID");
    let entries = storage.list(&user).await.expect("inbox read");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].partner.to_string(), "bob@example.test");
    drop(storage);

    sqlx::query(&format!(
        "DROP INDEX {}.idx_inbox_entries_user_updated",
        fixture.target
    ))
    .execute(&fixture.admin)
    .await
    .expect("remove required index");
    assert!(matches!(
        DatabaseInboxStorage::attach_existing(runtime.clone()).await,
        Err(InboxRuntimeAttachError::MissingIndex {
            table: "inbox_entries",
            index: "idx_inbox_entries_user_updated"
        })
    ));
    let missing: bool = sqlx::query_scalar(&format!(
        "SELECT pg_catalog.to_regclass('{}.idx_inbox_entries_user_updated') IS NULL",
        fixture.target
    ))
    .fetch_one(&fixture.admin)
    .await
    .expect("inspect missing index");
    assert!(missing, "runtime attachment must not recreate the index");
    bootstrap_inbox_owner_schema(&owner)
        .await
        .expect("owner repairs index");

    sqlx::query(&format!(
        "ALTER TABLE {}.inbox_entries DROP COLUMN call_duration",
        fixture.target
    ))
    .execute(&fixture.admin)
    .await
    .expect("remove required column");
    assert!(matches!(
        DatabaseInboxStorage::attach_existing(runtime.clone()).await,
        Err(InboxRuntimeAttachError::Relation {
            relation: "inbox_entries",
            ..
        })
    ));
    let missing: bool = sqlx::query_scalar(&format!(
        "SELECT NOT EXISTS (SELECT 1 FROM information_schema.columns \
         WHERE table_schema = '{}' AND table_name = 'inbox_entries' \
           AND column_name = 'call_duration')",
        fixture.target
    ))
    .fetch_one(&fixture.admin)
    .await
    .expect("inspect missing column");
    assert!(missing, "runtime attachment must not add the column");
    bootstrap_inbox_owner_schema(&owner)
        .await
        .expect("owner repairs column");

    sqlx::query(&format!(
        "ALTER TABLE {}.inbox_entries ALTER COLUMN last_updated TYPE INTEGER",
        fixture.target
    ))
    .execute(&fixture.admin)
    .await
    .expect("restore legacy timestamp width");
    // A reused SQLx connection can reject the old prepared projection before
    // the catalog check. Either path must refuse attachment.
    match DatabaseInboxStorage::attach_existing(runtime.clone()).await {
        Err(InboxRuntimeAttachError::InvalidColumn {
            table: "inbox_entries",
            column: "last_updated",
            ..
        }) => {}
        Err(InboxRuntimeAttachError::Relation {
            relation: "inbox_entries",
            source: DatabaseError::Internal(sqlx::Error::Database(error)),
        }) if error.code().as_deref() == Some("0A000") => {}
        Err(error) => panic!("unexpected timestamp-width error: {error:?}"),
        Ok(_) => panic!("legacy timestamp width must refuse attachment"),
    }
    let fresh_pool = attested_pool(
        fixture.runtime_options.clone(),
        config,
        1,
        Duration::from_secs(3),
    )
    .expect("fresh attested connection after owner DDL");
    let fresh_database = waddle_server::test_support::database_from_attested_postgres_pool(
        "fresh inbox runtime",
        fresh_pool,
    );
    assert!(matches!(
        DatabaseInboxStorage::attach_existing(fresh_database.clone()).await,
        Err(InboxRuntimeAttachError::InvalidColumn {
            table: "inbox_entries",
            column: "last_updated",
            ..
        })
    ));
    drop(fresh_database);
    bootstrap_inbox_owner_schema(&owner)
        .await
        .expect("owner widens timestamp");

    sqlx::query(&format!(
        "ALTER TABLE {}.groupchat_notification_recovery ALTER COLUMN message_key DROP NOT NULL",
        fixture.target
    ))
    .execute(&fixture.admin)
    .await
    .expect("weaken recovery message key");
    assert!(matches!(
        DatabaseInboxStorage::attach_existing(runtime.clone()).await,
        Err(InboxRuntimeAttachError::InvalidColumn {
            table: "groupchat_notification_recovery",
            column: "message_key",
            ..
        })
    ));
    sqlx::query(&format!(
        "ALTER TABLE {}.groupchat_notification_recovery ALTER COLUMN message_key SET NOT NULL",
        fixture.target
    ))
    .execute(&fixture.admin)
    .await
    .expect("restore recovery message key");

    sqlx::query(&format!(
        "ALTER TABLE {}.inbox_entries DROP CONSTRAINT inbox_entries_pkey",
        fixture.target
    ))
    .execute(&fixture.admin)
    .await
    .expect("remove inbox primary key");
    assert!(matches!(
        DatabaseInboxStorage::attach_existing(runtime.clone()).await,
        Err(InboxRuntimeAttachError::InvalidPrimaryKey {
            table: "inbox_entries"
        })
    ));
    sqlx::query(&format!(
        "ALTER TABLE {}.inbox_entries ADD PRIMARY KEY (user_jid, partner_jid, thread_id)",
        fixture.target
    ))
    .execute(&fixture.admin)
    .await
    .expect("restore inbox primary key");

    sqlx::query(&format!(
        "REVOKE SELECT ON {}.inbox_entries FROM {}",
        fixture.target, fixture.runtime
    ))
    .execute(&fixture.admin)
    .await
    .expect("revoke required relation read");
    assert!(matches!(
        DatabaseInboxStorage::attach_existing(runtime.clone()).await,
        Err(InboxRuntimeAttachError::Relation {
            relation: "inbox_entries",
            ..
        })
    ));

    drop(runtime);
    pool.global_actor().kill();
    pool.global_actor().wait_for_shutdown().await;
    drop(pool);
    drop(owner);
    fixture.cleanup().await;
}

#[cfg(feature = "test-support")]
#[tokio::test]
async fn inbox_runtime_attach_bounds_lock_wait_and_releases_main_lane() {
    use waddle_server::inbox::{
        bootstrap_inbox_owner_schema, DatabaseInboxStorage, InboxRuntimeAttachError,
    };

    async fn assert_main_usable(database: &Database) {
        tokio::time::timeout(Duration::from_secs(3), async {
            let mut tx = database.begin().await.expect("main lane after refusal");
            let mut rows = tx.query("SELECT 1::bigint", ()).await.expect("main query");
            assert_eq!(
                rows.next()
                    .await
                    .expect("row")
                    .expect("value")
                    .get::<i64>(0)
                    .expect("integer"),
                1
            );
            drop(rows);
            tx.commit().await.expect("release main transaction");
        })
        .await
        .expect("main lane must be released while owner lock remains held");
    }

    async fn assert_no_runtime_transaction(admin: &PgPool, role: &str) {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let active: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM pg_catalog.pg_stat_activity \
                     WHERE usename = $1 AND xact_start IS NOT NULL",
                )
                .bind(role)
                .fetch_one(admin)
                .await
                .expect("inspect runtime transactions");
                if active == 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("refusal must release the database transaction");
    }

    let check_error = |result: Result<DatabaseInboxStorage, InboxRuntimeAttachError>,
                       code: &str| match result {
        Err(InboxRuntimeAttachError::Relation {
            relation: "inbox_entries",
            source: DatabaseError::Internal(sqlx::Error::Database(error)),
        }) if error.code().as_deref() == Some(code) => {}
        Err(error) => panic!("unexpected attachment error: {error:?}"),
        Ok(_) => panic!("locked inbox must refuse attachment"),
    };
    let _serial = CATALOG_GRANT_LOCK.lock().await;
    let Some(url) = test_url() else { return };
    let fixture = Fixture::new(url).await;
    let owner = Database::from_config(
        "inbox owner",
        &DatabaseConfig::new(
            DatabaseDriver::Postgres,
            url_with_schema(&fixture.base_url, &fixture.target),
        ),
    )
    .await
    .expect("owner database");
    bootstrap_inbox_owner_schema(&owner)
        .await
        .expect("owner prepares inbox");
    let config = install(
        &fixture.installer_options,
        fixture.config(),
        fixture.operation_id,
    )
    .await
    .expect("install attestor");
    for table in ["inbox_entries", "groupchat_notification_recovery"] {
        sqlx::query(&format!(
            "GRANT SELECT ON {}.{table} TO {}",
            fixture.target, fixture.runtime
        ))
        .execute(&fixture.admin)
        .await
        .expect("grant reads");
    }
    let pool = waddle_server::test_support::database_pool_from_attested_postgres_pool(
        "bounded inbox",
        attested_pool(
            fixture.runtime_options.clone(),
            config.clone(),
            2,
            Duration::from_secs(3),
        )
        .expect("attested pool"),
        1,
        1,
    )
    .await
    .expect("main and ingress lanes");
    let runtime = pool.global().clone();
    DatabaseInboxStorage::attach_existing(runtime.clone())
        .await
        .expect("uncontended attachment");
    let mut blocker = fixture.admin.begin().await.expect("owner lock transaction");
    sqlx::query(&format!(
        "LOCK TABLE {}.inbox_entries IN ACCESS EXCLUSIVE MODE",
        fixture.target
    ))
    .execute(&mut *blocker)
    .await
    .expect("hold conflicting owner lock");
    let result = tokio::time::timeout(
        Duration::from_secs(9),
        DatabaseInboxStorage::attach_existing(runtime.clone()),
    )
    .await
    .expect("default lock wait must be bounded");
    check_error(result, "55P03");
    assert_main_usable(&runtime).await;
    assert_no_runtime_transaction(&fixture.admin, &fixture.runtime).await;

    for (options, expected) in [
        (
            [("lock_timeout", "200ms"), ("statement_timeout", "0")],
            "55P03",
        ),
        (
            [("lock_timeout", "0"), ("statement_timeout", "200ms")],
            "57014",
        ),
    ] {
        let strict_pool = attested_pool(
            fixture.runtime_options.clone().options(options),
            config.clone(),
            1,
            Duration::from_secs(3),
        )
        .expect("attested pool with stricter session bound");
        let strict = waddle_server::test_support::database_from_attested_postgres_pool(
            "strict inbox",
            strict_pool,
        );
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            DatabaseInboxStorage::attach_existing(strict.clone()),
        )
        .await
        .expect("a tighter inherited setting must not be loosened");
        check_error(result, expected);
        assert_main_usable(&strict).await;
        assert_no_runtime_transaction(&fixture.admin, &fixture.runtime).await;
        drop(strict);
    }
    blocker.rollback().await.expect("release owner lock");
    DatabaseInboxStorage::attach_existing(runtime.clone())
        .await
        .expect("attachment after owner release");
    drop(runtime);
    pool.global_actor().kill();
    pool.global_actor().wait_for_shutdown().await;
    drop(pool);
    drop(owner);
    fixture.cleanup().await;
}

#[cfg(feature = "test-support")]
#[tokio::test]
async fn inbox_attach_timeout_setup_does_not_pin_snapshot() {
    let Some(url) = test_url() else { return };
    let db = PgPool::connect(&url).await.expect("PostgreSQL pool");
    let schema = format!("inbox_snapshot_{}", uuid::Uuid::new_v4().simple());
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&db)
        .await
        .expect("test schema");
    sqlx::query(&format!(
        "CREATE TABLE {schema}.probe (value integer NOT NULL)"
    ))
    .execute(&db)
    .await
    .expect("probe table");
    sqlx::query(&format!("INSERT INTO {schema}.probe VALUES (0)"))
        .execute(&db)
        .await
        .expect("seed probe");

    let mut tx = db.begin().await.expect("read-only transaction");
    for command in [
        "SET TRANSACTION ISOLATION LEVEL READ COMMITTED READ ONLY",
        "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY",
        "SHOW lock_timeout",
        "SET LOCAL lock_timeout = '5s'",
        "SHOW statement_timeout",
        "SET LOCAL statement_timeout = '10s'",
    ] {
        if command.starts_with("SHOW ") {
            let rows = sqlx::query(command)
                .fetch_all(&mut *tx)
                .await
                .expect("attachment setting");
            assert_eq!(rows.len(), 1);
        } else {
            sqlx::query(command)
                .execute(&mut *tx)
                .await
                .expect("attachment setup");
        }
    }
    sqlx::query(&format!("UPDATE {schema}.probe SET value = 1"))
        .execute(&db)
        .await
        .expect("concurrent committed update");
    let value: i32 = sqlx::query_scalar(&format!("SELECT value FROM {schema}.probe"))
        .fetch_one(&mut *tx)
        .await
        .expect("first snapshot read");
    assert_eq!(value, 1, "timeout setup must not pin the earlier snapshot");
    tx.rollback().await.expect("close transaction");

    sqlx::query(&format!("UPDATE {schema}.probe SET value = 0"))
        .execute(&db)
        .await
        .expect("reset probe");
    let mut control = db.begin().await.expect("control transaction");
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *control)
        .await
        .expect("control isolation");
    let before: i32 = sqlx::query_scalar(&format!("SELECT value FROM {schema}.probe"))
        .fetch_one(&mut *control)
        .await
        .expect("pin control snapshot");
    sqlx::query(&format!("UPDATE {schema}.probe SET value = 1"))
        .execute(&db)
        .await
        .expect("concurrent control update");
    let after: i32 = sqlx::query_scalar(&format!("SELECT value FROM {schema}.probe"))
        .fetch_one(&mut *control)
        .await
        .expect("read control snapshot");
    assert_eq!(
        (before, after),
        (0, 0),
        "negative control must pin a snapshot"
    );
    control.rollback().await.expect("close control");
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(&db)
        .await
        .expect("drop test schema");
    db.close().await;
}

#[cfg(feature = "test-support")]
#[tokio::test]
async fn verified_global_attachment_checks_identity_ledger_grants_and_shared_capacity() {
    let _serial = CATALOG_GRANT_LOCK.lock().await;
    let Some(url) = test_url() else { return };
    let fixture = Fixture::new(url).await;
    let boundary_url = url_with_schema(&fixture.base_url, &fixture.target);
    let owner = Database::from_config(
        "verified attachment owner",
        &DatabaseConfig::new(DatabaseDriver::Postgres, boundary_url),
    )
    .await
    .expect("owner database");
    MigrationRunner::single()
        .run(&owner)
        .await
        .expect("complete migration ledger");
    drop(owner);
    let installed = install(
        &fixture.installer_options,
        fixture.config(),
        fixture.operation_id,
    )
    .await
    .expect("install restricted physical attestor");
    for relation in ["_lineage", "_migrations"] {
        sqlx::query(&format!(
            "GRANT SELECT ON {}.{relation} TO {}",
            fixture.target, fixture.runtime
        ))
        .execute(&fixture.admin)
        .await
        .expect("grant restricted catalog read");
    }
    let limits = RuntimePoolLimits {
        main_connections: 1,
        ingress_connections: 1,
        acquire_timeout: Duration::from_secs(3),
    };

    assert_verified_pool_capacity(&fixture, &installed, limits).await;
    assert_verified_control_plane_pool(&fixture, &installed, limits).await;
    assert_operator_runtime_handoff(&fixture, limits).await;
    assert_attested_pool_pair_refusals(&fixture, &installed).await;
    assert_verified_expected_identity(&fixture, &installed, limits).await;
    assert_verified_budget_validation(&fixture, &installed, limits).await;
    assert_verified_revoked_grants(&fixture, &installed, limits).await;
    assert_verified_ledger(&fixture, &installed, limits).await;
    fixture.cleanup().await;
}

#[cfg(feature = "test-support")]
async fn assert_operator_runtime_handoff(fixture: &Fixture, limits: RuntimePoolLimits) {
    use waddle_server::db::runtime_startup::{RuntimeStartupError, RuntimeStartupIdentity};

    const RELEASE_GIT_SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    let physical = fixture
        .lineage
        .postgres_identity
        .as_ref()
        .expect("physical identity");
    let unreachable = format!(
        "postgres://{}@127.0.0.1:1/{}?sslmode=verify-full",
        fixture.runtime, fixture.database_name
    );
    let configured_options =
        PgConnectOptions::from_str(&unreachable).expect("runtime endpoint options");
    let mut document = serde_json::json!({
        "version": 3,
        "release_git_sha": RELEASE_GIT_SHA,
        "deployment_uuid": fixture.lineage.deployment_uuid.to_string(),
        "lineage_uuid": fixture.lineage.lineage_uuid.to_string(),
        "system_identifier": physical.system_identifier.to_string(),
        "database_oid": physical.database.oid,
        "database_name": physical.database.name.0,
        "schema_oid": physical.schema.oid,
        "schema_name": physical.schema.name.0,
        "installer_login": fixture.installer,
        "runtime_login": fixture.runtime,
        "definer_role": fixture.definer,
        "trusted_schema": fixture.trusted,
        "cutover": {
            "transition_id": uuid::Uuid::new_v4().to_string(),
            "primary": {
                "provider": "test-postgresql",
                "cluster_id": "fixture-cluster",
                "instance_id": "fixture-primary",
                "endpoint_host": configured_options.get_host(),
                "endpoint_port": configured_options.get_port(),
                "endpoint_socket_dir": configured_options.get_socket().map(|path| path.to_string_lossy().into_owned()),
                "observation_record_id": uuid::Uuid::new_v4().to_string(),
            },
            "old_runtime": {
                "login": fixture.outsider,
                "role_oid": 4000000015_u32,
                "credential_cutoff_record_id": uuid::Uuid::new_v4().to_string(),
            },
            "listener_cutoff_record_id": uuid::Uuid::new_v4().to_string(),
            "backend_cutoff_record_id": uuid::Uuid::new_v4().to_string(),
            "prepared_transaction_cutoff_record_id": uuid::Uuid::new_v4().to_string(),
            "mutator_policy": {
                "mode": "quiesced_for_serving_interval",
                "record_id": uuid::Uuid::new_v4().to_string(),
            },
        },
        // Structurally valid synthetic pins exercise document admission only.
        // The endpoint below is unreachable, so preflight must fail closed.
        "pins": {
            "database_owner_role_oid": 4000000001_u32,
            "schema_owner_role_oid": 4000000002_u32,
            "runtime_role_oid": 4000000003_u32,
            "installer_role_oid": 4000000004_u32,
            "definer_role_oid": 4000000005_u32,
            "trusted_schema_oid": 4000000006_u32,
            "lineage_relation_oid": 4000000007_u32,
            "lineage_primary_index_oid": 4000000008_u32,
            "attestor_function_oid": 4000000009_u32,
            "installation_operation_id": fixture.operation_id.to_string(),
            "ledger_relation_oid": 4000000010_u32,
            "ledger_primary_index_oid": 4000000011_u32,
            "epoch_relation_oid": 4000000012_u32,
            "epoch_primary_index_oid": 4000000013_u32,
            "guard_manifest_relation_oid": 4000000014_u32,
        },
    });
    let lineage = LineageConfig {
        deployment_uuid: Some(fixture.lineage.deployment_uuid),
        action: None,
    };
    let identity =
        RuntimeStartupIdentity::from_json(&document.to_string(), &lineage, RELEASE_GIT_SHA)
            .expect("operator identity document");
    document["version"] = 2.into();
    assert!(matches!(
        RuntimeStartupIdentity::from_json(&document.to_string(), &lineage, RELEASE_GIT_SHA),
        Err(RuntimeStartupError::InvalidDocument)
    ));
    document["version"] = 3.into();
    let mut missing_pin = document.clone();
    missing_pin["pins"]
        .as_object_mut()
        .expect("pin object")
        .remove("ledger_relation_oid");
    assert!(matches!(
        RuntimeStartupIdentity::from_json(&missing_pin.to_string(), &lineage, RELEASE_GIT_SHA),
        Err(RuntimeStartupError::InvalidDocument)
    ));
    let oversized = format!("{}{}", document, " ".repeat(16 * 1024));
    assert!(matches!(
        RuntimeStartupIdentity::from_json(&oversized, &lineage, RELEASE_GIT_SHA),
        Err(RuntimeStartupError::InvalidDocument)
    ));
    let mut missing_cutoff = document.clone();
    missing_cutoff["cutover"]
        .as_object_mut()
        .expect("cutover object")
        .remove("backend_cutoff_record_id");
    assert!(matches!(
        RuntimeStartupIdentity::from_json(&missing_cutoff.to_string(), &lineage, RELEASE_GIT_SHA),
        Err(RuntimeStartupError::InvalidDocument)
    ));
    let mut unsupported_cooperative = document.clone();
    unsupported_cooperative["cutover"]["mutator_policy"]["mode"] =
        "cooperative_catalog_fence_v1".into();
    assert!(matches!(
        RuntimeStartupIdentity::from_json(
            &unsupported_cooperative.to_string(),
            &lineage,
            RELEASE_GIT_SHA,
        ),
        Err(RuntimeStartupError::CooperativeMutatorPolicyUnavailable)
    ));
    let mut old_boolean_only = document.clone();
    old_boolean_only["operator_asserts_direct_fenced_primary"] = true.into();
    assert!(matches!(
        RuntimeStartupIdentity::from_json(&old_boolean_only.to_string(), &lineage, RELEASE_GIT_SHA,),
        Err(RuntimeStartupError::InvalidDocument)
    ));
    let mut same_old_login = document.clone();
    same_old_login["cutover"]["old_runtime"]["login"] = fixture.runtime.clone().into();
    assert!(matches!(
        RuntimeStartupIdentity::from_json(&same_old_login.to_string(), &lineage, RELEASE_GIT_SHA,),
        Err(RuntimeStartupError::OldRuntimePrincipalMismatch)
    ));
    let mut same_old_oid = document.clone();
    same_old_oid["cutover"]["old_runtime"]["role_oid"] =
        same_old_oid["pins"]["runtime_role_oid"].clone();
    assert!(matches!(
        RuntimeStartupIdentity::from_json(&same_old_oid.to_string(), &lineage, RELEASE_GIT_SHA,),
        Err(RuntimeStartupError::OldRuntimePrincipalMismatch)
    ));
    let mut conflicting_installer_login = document.clone();
    conflicting_installer_login["cutover"]["old_runtime"]["login"] =
        fixture.installer.clone().into();
    assert!(matches!(
        RuntimeStartupIdentity::from_json(
            &conflicting_installer_login.to_string(),
            &lineage,
            RELEASE_GIT_SHA,
        ),
        Err(RuntimeStartupError::InvalidDocument)
    ));
    let mut conflicting_definer_oid = document.clone();
    conflicting_definer_oid["cutover"]["old_runtime"]["role_oid"] =
        document["pins"]["definer_role_oid"].clone();
    assert!(matches!(
        RuntimeStartupIdentity::from_json(
            &conflicting_definer_oid.to_string(),
            &lineage,
            RELEASE_GIT_SHA,
        ),
        Err(RuntimeStartupError::InvalidDocument)
    ));
    assert!(matches!(
        RuntimeStartupIdentity::from_json(
            &document.to_string(),
            &lineage,
            "0123456789abcdef0123456789abcdef01234568",
        ),
        Err(RuntimeStartupError::ReleaseMismatch)
    ));
    let mut wrong_deployment = lineage.clone();
    wrong_deployment.deployment_uuid = Some(DeploymentUuid(uuid::Uuid::new_v4()));
    assert!(matches!(
        RuntimeStartupIdentity::from_json(
            &document.to_string(),
            &wrong_deployment,
            RELEASE_GIT_SHA,
        ),
        Err(RuntimeStartupError::DeploymentMismatch)
    ));
    let mut owner_action = lineage.clone();
    owner_action.action = Some(lineage::LineageAction::Enroll);
    assert!(matches!(
        RuntimeStartupIdentity::from_json(&document.to_string(), &owner_action, RELEASE_GIT_SHA),
        Err(RuntimeStartupError::OperatorActionConfigured)
    ));
    assert!(matches!(
        identity
            .preflight("postgres://example.test/other?sslmode=disable", limits,)
            .await,
        Err(RuntimeStartupError::DatabaseNameMismatch)
    ));
    let wrong_primary = format!(
        "postgres://{}@example.test/{}?sslmode=verify-full",
        fixture.runtime, fixture.database_name
    );
    assert!(matches!(
        identity.preflight(&wrong_primary, limits).await,
        Err(RuntimeStartupError::PrimaryEndpointMismatch)
    ));
    let wrong_port = format!(
        "postgres://{}@{}:{}/{}?sslmode=verify-full",
        fixture.runtime,
        configured_options.get_host(),
        configured_options.get_port() + 1,
        fixture.database_name
    );
    assert!(matches!(
        identity.preflight(&wrong_port, limits).await,
        Err(RuntimeStartupError::PrimaryEndpointMismatch)
    ));
    let insecure = format!(
        "postgres://{}@{}:{}/{}?sslmode=disable",
        fixture.runtime,
        configured_options.get_host(),
        configured_options.get_port(),
        fixture.database_name
    );
    assert!(matches!(
        identity.preflight(&insecure, limits).await,
        Err(RuntimeStartupError::UnauthenticatedTcp)
    ));
    assert!(matches!(
        identity.preflight(&unreachable, limits).await,
        Err(RuntimeStartupError::PinnedPreflightIndeterminate(_))
    ));

    let temp = tempfile::tempdir().expect("startup gate directory");
    let port_file = temp.path().join("port");
    let mut server = tokio::process::Command::new(waddle_ws_test_support::waddle_server_binary());
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("WADDLE_")
            || key.to_string_lossy().starts_with("OTEL_")
        {
            server.env_remove(key);
        }
    }
    server
        .env(
            "WADDLE_SESSION_KEY",
            "integration-test-session-key-32-bytes-long",
        )
        .env(
            "WADDLE_OCCUPANT_ID_SECRET",
            "integration-test-occupant-id-secret-32-bytes-long",
        )
        .env("WADDLE_DB_DRIVER", "postgres")
        .env("WADDLE_DATABASE_URL", &wrong_port)
        .env("WADDLE_GIT_SHA", RELEASE_GIT_SHA)
        .env(
            "WADDLE_DEPLOYMENT_UUID",
            fixture.lineage.deployment_uuid.to_string(),
        )
        .env("WADDLE_DB_RUNTIME_ATTESTATION", document.to_string())
        .env("WADDLE_HTTP_ADDR", "127.0.0.1:0")
        .env("WADDLE_HTTP_PORT_FILE", &port_file)
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(20), server.output())
        .await
        .expect("restricted startup finishes")
        .expect("start server binary");
    assert!(
        !output.status.success(),
        "a mismatched primary endpoint must refuse before serving"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("operator-recorded primary endpoint"),
        "unexpected startup refusal: {stderr}"
    );
    assert!(
        !port_file.exists(),
        "the HTTP listener must not be published"
    );

    assert!(matches!(
        identity.preflight(&unreachable, limits).await,
        Err(RuntimeStartupError::PinnedPreflightIndeterminate(_))
    ));
}

#[cfg(feature = "test-support")]
async fn assert_verified_control_plane_pool(
    fixture: &Fixture,
    installed: &PhysicalAttestationConfig,
    limits: RuntimePoolLimits,
) {
    let other_schema_options =
        PgConnectOptions::from_str(&url_with_schema(&fixture.base_url, "public"))
            .expect("other-schema options")
            .username(&fixture.runtime);
    assert!(
        attach_verified_global_runtime_with_control_plane(
            fixture.runtime_options.clone(),
            other_schema_options,
            installed.clone(),
            &fixture.lineage,
            limits,
            ControlPlanePoolLimits {
                connections: 1,
                acquire_timeout: Duration::from_millis(500),
            },
        )
        .await
        .is_err(),
        "a control-plane pool attached to the wrong active schema must refuse"
    );

    let attached = attach_verified_global_runtime_with_control_plane(
        fixture.runtime_options.clone(),
        fixture.runtime_options.clone(),
        installed.clone(),
        &fixture.lineage,
        limits,
        ControlPlanePoolLimits {
            connections: 1,
            acquire_timeout: Duration::from_millis(500),
        },
    )
    .await
    .expect("verified attachment with separate control-plane pool");
    let observations =
        waddle_server::test_support::observe_verified_attachment(&attached, &fixture.admin)
            .await
            .expect("inspect separately attested control-plane pool");
    assert!(observations.has_control_plane_pool);
    assert_eq!(
        observations.control_plane_identity,
        Some((
            fixture.database_name.clone(),
            fixture.target.clone(),
            fixture.runtime.clone(),
        )),
        "control plane uses the same physical database, schema, and runtime login"
    );
    assert!(observations.second_control_plane_blocked);
    assert!(observations.main_available_while_control_plane_busy);
    assert!(observations.control_plane_available_while_main_busy);

    // The idle control-plane session must be re-attested on every checkout,
    // including after trusted lineage or grant state changes.
    let wrong_lineage = LineageUuid::new();
    sqlx::query(&format!(
        "UPDATE {}._lineage SET lineage_uuid = $1 WHERE id = 1",
        fixture.target
    ))
    .bind(wrong_lineage.to_string())
    .execute(&fixture.admin)
    .await
    .expect("drift trusted lineage after attachment");
    assert!(
        waddle_server::test_support::probe_verified_control_plane(&attached)
            .await
            .is_err(),
        "control-plane checkout must refuse changed lineage"
    );
    sqlx::query(&format!(
        "UPDATE {}._lineage SET lineage_uuid = $1 WHERE id = 1",
        fixture.target
    ))
    .bind(fixture.lineage.lineage_uuid.to_string())
    .execute(&fixture.admin)
    .await
    .expect("restore trusted lineage");
    waddle_server::test_support::probe_verified_control_plane(&attached)
        .await
        .expect("control-plane checkout recovers after lineage is restored");

    sqlx::query(&format!(
        "REVOKE EXECUTE ON FUNCTION {}.read_physical_identity() FROM {}",
        fixture.trusted, fixture.runtime
    ))
    .execute(&fixture.admin)
    .await
    .expect("revoke trusted attestor grant after attachment");
    assert!(
        waddle_server::test_support::probe_verified_control_plane(&attached)
            .await
            .is_err(),
        "control-plane checkout must refuse revoked attestor access"
    );
    sqlx::query(&format!(
        "GRANT EXECUTE ON FUNCTION {}.read_physical_identity() TO {}",
        fixture.trusted, fixture.runtime
    ))
    .execute(&fixture.admin)
    .await
    .expect("restore trusted attestor grant");
    waddle_server::test_support::probe_verified_control_plane(&attached)
        .await
        .expect("control-plane checkout recovers after the attestor grant is restored");
}

#[cfg(feature = "test-support")]
async fn assert_attested_pool_pair_refusals(
    fixture: &Fixture,
    installed: &PhysicalAttestationConfig,
) {
    let wrong_lineage = {
        let mut lineage = fixture.lineage.clone();
        lineage.lineage_uuid = LineageUuid::new();
        fixture.with_lineage(lineage)
    };
    let main = attested_pool(
        fixture.runtime_options.clone(),
        installed.clone(),
        2,
        Duration::from_secs(3),
    )
    .expect("attested main pool");
    let control_plane = attested_pool(
        fixture.runtime_options.clone(),
        wrong_lineage,
        1,
        Duration::from_secs(3),
    )
    .expect("attested mismatched control-plane pool");
    assert!(matches!(
        waddle_server::test_support::database_pool_from_attested_postgres_pools(
            "mismatched attested pools",
            main,
            Some((control_plane, 1)),
            1,
            1,
        )
        .await,
        Err(DatabaseError::PhysicalAttestation(
            PhysicalAttestationError::Mismatch {
                field: "control-plane pool attestation configuration"
            }
        ))
    ));

    let main = attested_pool(
        fixture.runtime_options.clone(),
        installed.clone(),
        2,
        Duration::from_secs(3),
    )
    .expect("attested main pool");
    let control_plane = attested_pool(
        fixture.runtime_options.clone(),
        installed.clone(),
        2,
        Duration::from_secs(3),
    )
    .expect("attested control-plane pool with excess capacity");
    assert!(matches!(
        waddle_server::test_support::database_pool_from_attested_postgres_pools(
            "oversized control-plane pool",
            main,
            Some((control_plane, 1)),
            1,
            1,
        )
        .await,
        Err(DatabaseError::AttestedPoolLaneCapacityMismatch {
            expected: 1,
            actual: 2
        })
    ));

    let main = attested_pool(
        fixture.runtime_options.clone(),
        installed.clone(),
        2,
        Duration::from_secs(3),
    )
    .expect("attested main pool with active lease");
    let main_lease = main.acquire_for_test().await.expect("hold main pool lease");
    let control_plane = attested_pool(
        fixture.runtime_options.clone(),
        installed.clone(),
        1,
        Duration::from_secs(3),
    )
    .expect("attested control-plane pool");
    assert!(matches!(
        waddle_server::test_support::database_pool_from_attested_postgres_pools(
            "leased main pool",
            main,
            Some((control_plane, 1)),
            1,
            1,
        )
        .await,
        Err(DatabaseError::PhysicalAttestation(
            PhysicalAttestationError::ActivePoolLease
        ))
    ));
    drop(main_lease);

    let main = attested_pool(
        fixture.runtime_options.clone(),
        installed.clone(),
        2,
        Duration::from_secs(3),
    )
    .expect("attested main pool");
    let control_plane = attested_pool(
        fixture.runtime_options.clone(),
        installed.clone(),
        1,
        Duration::from_secs(3),
    )
    .expect("attested control-plane pool with active lease");
    let control_plane_lease = control_plane
        .acquire_for_test()
        .await
        .expect("hold control-plane pool lease");
    assert!(matches!(
        waddle_server::test_support::database_pool_from_attested_postgres_pools(
            "leased control-plane pool",
            main,
            Some((control_plane, 1)),
            1,
            1,
        )
        .await,
        Err(DatabaseError::PhysicalAttestation(
            PhysicalAttestationError::ActivePoolLease
        ))
    ));
    drop(control_plane_lease);
}

#[cfg(feature = "test-support")]
async fn assert_verified_pool_capacity(
    fixture: &Fixture,
    installed: &PhysicalAttestationConfig,
    limits: RuntimePoolLimits,
) {
    let attached = attach_verified_global_runtime(
        fixture.runtime_options.clone(),
        installed.clone(),
        &fixture.lineage,
        limits,
    )
    .await
    .expect("verified restricted global attachment");
    let observations =
        waddle_server::test_support::observe_verified_attachment(&attached, &fixture.admin)
            .await
            .expect("inspect private attachment and reserved admission");
    assert!(!observations.has_control_plane_pool);
    assert!(!observations.has_control_system_execute);
    assert!(observations.second_main_blocked);
    assert!(observations.second_ingress_blocked);
}

#[cfg(feature = "test-support")]
async fn assert_verified_expected_identity(
    fixture: &Fixture,
    installed: &PhysicalAttestationConfig,
    limits: RuntimePoolLimits,
) {
    let mut wrong = fixture.lineage.clone();
    wrong.lineage_uuid = LineageUuid::new();
    assert!(matches!(
        attach_verified_global_runtime(
            fixture.runtime_options.clone(),
            installed.clone(),
            &wrong,
            limits
        )
        .await,
        Err(RuntimeAttachmentError::ExpectedIdentityMismatch)
    ));
    assert!(matches!(
        attach_verified_global_runtime(
            fixture.runtime_options.clone(),
            fixture.with_lineage(wrong.clone()),
            &fixture.lineage,
            limits
        )
        .await,
        Err(RuntimeAttachmentError::ExpectedIdentityMismatch)
    ));
    assert!(
        attach_verified_global_runtime(
            fixture.runtime_options.clone(),
            fixture.with_lineage(wrong.clone()),
            &wrong,
            RuntimePoolLimits {
                acquire_timeout: Duration::from_millis(500),
                ..limits
            }
        )
        .await
        .is_err(),
        "agreement between configured identities cannot override the physical database"
    );
    let mut wrong_schema = fixture.lineage.clone();
    wrong_schema
        .postgres_identity
        .as_mut()
        .expect("PostgreSQL fixture identity")
        .schema
        .oid += 1;
    assert!(matches!(
        attach_verified_global_runtime(
            fixture.runtime_options.clone(),
            installed.clone(),
            &wrong_schema,
            limits
        )
        .await,
        Err(RuntimeAttachmentError::ExpectedIdentityMismatch)
    ));
    let mut missing_identity = fixture.lineage.clone();
    missing_identity.postgres_identity = None;
    assert!(matches!(
        attach_verified_global_runtime(
            fixture.runtime_options.clone(),
            installed.clone(),
            &missing_identity,
            limits
        )
        .await,
        Err(RuntimeAttachmentError::MissingExpectedPostgresIdentity)
    ));
    assert!(matches!(
        attach_verified_global_runtime(
            fixture.admin_options.clone(),
            installed.clone(),
            &fixture.lineage,
            limits
        )
        .await,
        Err(RuntimeAttachmentError::Database(
            DatabaseError::PhysicalAttestation(PhysicalAttestationError::WrongConfiguredLogin)
        ))
    ));
}

#[cfg(feature = "test-support")]
async fn assert_verified_budget_validation(
    fixture: &Fixture,
    installed: &PhysicalAttestationConfig,
    limits: RuntimePoolLimits,
) {
    for (main, ingress, which) in [(0, 1, "main"), (1, 0, "ingress")] {
        assert!(matches!(
            attach_verified_global_runtime(
                fixture.runtime_options.clone(),
                installed.clone(),
                &fixture.lineage,
                RuntimePoolLimits {
                    main_connections: main,
                    ingress_connections: ingress,
                    ..limits
                }
            )
            .await,
            Err(RuntimeAttachmentError::Database(DatabaseError::PoolSizeZero {
                which: actual
            })) if actual == which
        ));
    }
    assert!(matches!(
        attach_verified_global_runtime(
            fixture.runtime_options.clone(),
            installed.clone(),
            &fixture.lineage,
            RuntimePoolLimits {
                main_connections: u32::MAX,
                ingress_connections: 1,
                ..limits
            }
        )
        .await,
        Err(RuntimeAttachmentError::Database(
            DatabaseError::PoolSizeOverflow
        ))
    ));
    assert!(matches!(
        attach_verified_global_runtime(
            fixture.runtime_options.clone(),
            installed.clone(),
            &fixture.lineage,
            RuntimePoolLimits {
                main_connections: MAX_VERIFIED_RUNTIME_POOL_CONNECTIONS,
                ingress_connections: 1,
                ..limits
            }
        )
        .await,
        Err(RuntimeAttachmentError::PoolCapacityExceeded {
            requested,
            maximum: MAX_VERIFIED_RUNTIME_POOL_CONNECTIONS
        }) if requested == MAX_VERIFIED_RUNTIME_POOL_CONNECTIONS + 1
    ));
    let at_limit = attach_verified_global_runtime(
        fixture.runtime_options.clone(),
        installed.clone(),
        &fixture.lineage,
        RuntimePoolLimits {
            main_connections: MAX_VERIFIED_RUNTIME_POOL_CONNECTIONS - 1,
            ingress_connections: 1,
            ..limits
        },
    )
    .await
    .expect("the resource safety bound itself is accepted");
    drop(at_limit);
}

#[cfg(feature = "test-support")]
async fn assert_verified_revoked_grants(
    fixture: &Fixture,
    installed: &PhysicalAttestationConfig,
    limits: RuntimePoolLimits,
) {
    sqlx::query(&format!(
        "REVOKE SELECT ON {}._migrations FROM {}",
        fixture.target, fixture.runtime
    ))
    .execute(&fixture.admin)
    .await
    .expect("revoke runtime ledger read");
    assert!(matches!(
        attach_verified_global_runtime(
            fixture.runtime_options.clone(),
            installed.clone(),
            &fixture.lineage,
            limits
        )
        .await,
        Err(RuntimeAttachmentError::Database(_))
    ));
    sqlx::query(&format!(
        "GRANT SELECT ON {}._migrations TO {}",
        fixture.target, fixture.runtime
    ))
    .execute(&fixture.admin)
    .await
    .expect("restore runtime ledger read");

    sqlx::query(&format!(
        "REVOKE EXECUTE ON FUNCTION {}.read_physical_identity() FROM {}",
        fixture.trusted, fixture.runtime
    ))
    .execute(&fixture.admin)
    .await
    .expect("revoke attestor execution");
    assert!(
        attach_verified_global_runtime(
            fixture.runtime_options.clone(),
            installed.clone(),
            &fixture.lineage,
            RuntimePoolLimits {
                acquire_timeout: Duration::from_millis(500),
                ..limits
            }
        )
        .await
        .is_err(),
        "an unavailable physical attestor cannot produce a verified handle"
    );
    sqlx::query(&format!(
        "GRANT EXECUTE ON FUNCTION {}.read_physical_identity() TO {}",
        fixture.trusted, fixture.runtime
    ))
    .execute(&fixture.admin)
    .await
    .expect("restore attestor execution");
}

#[cfg(feature = "test-support")]
async fn assert_verified_ledger(
    fixture: &Fixture,
    installed: &PhysicalAttestationConfig,
    limits: RuntimePoolLimits,
) {
    let (version, checksum): (i64, String) = sqlx::query_as(&format!(
        "SELECT version, checksum FROM {}._migrations ORDER BY version DESC LIMIT 1",
        fixture.target
    ))
    .fetch_one(&fixture.admin)
    .await
    .expect("save last migration checksum");
    sqlx::query(&format!(
        "UPDATE {}._migrations SET checksum = NULL WHERE version = $1",
        fixture.target
    ))
    .bind(version)
    .execute(&fixture.admin)
    .await
    .expect("remove committed checksum");
    assert!(matches!(
        attach_verified_global_runtime(
            fixture.runtime_options.clone(),
            installed.clone(),
            &fixture.lineage,
            limits
        )
        .await,
        Err(RuntimeAttachmentError::Database(
            DatabaseError::MigrationLedger(MigrationLedgerError::MissingChecksum { .. })
        ))
    ));
    let persisted_checksum: Option<String> = sqlx::query_scalar(&format!(
        "SELECT checksum FROM {}._migrations WHERE version = $1",
        fixture.target
    ))
    .bind(version)
    .fetch_one(&fixture.admin)
    .await
    .expect("read unchanged checksum");
    assert_eq!(persisted_checksum, None, "attachment must not backfill");
    sqlx::query(&format!(
        "UPDATE {}._migrations SET checksum = $1 WHERE version = $2",
        fixture.target
    ))
    .bind(checksum)
    .bind(version)
    .execute(&fixture.admin)
    .await
    .expect("restore checksum");
    sqlx::query(&format!(
        "DELETE FROM {}._migrations WHERE version = $1",
        fixture.target
    ))
    .bind(version)
    .execute(&fixture.admin)
    .await
    .expect("remove latest migration record");
    assert!(matches!(
        attach_verified_global_runtime(
            fixture.runtime_options.clone(),
            installed.clone(),
            &fixture.lineage,
            limits
        )
        .await,
        Err(RuntimeAttachmentError::Database(
            DatabaseError::MigrationLedger(MigrationLedgerError::PendingMigration { .. })
        ))
    ));
}

#[cfg(feature = "test-support")]
async fn set_runtime_temp_privilege(fixture: &Fixture, granted: bool) {
    let statement = if granted {
        format!(
            "GRANT TEMPORARY ON DATABASE {} TO {}",
            fixture.database_name, fixture.runtime
        )
    } else {
        format!(
            "REVOKE TEMPORARY ON DATABASE {} FROM {}",
            fixture.database_name, fixture.runtime
        )
    };
    sqlx::query(&statement)
        .execute(&fixture.admin)
        .await
        .expect("adjust disposable runtime TEMP privilege");
}

#[cfg(feature = "test-support")]
async fn ingress_message_count(pool: &PgPool, target: &str) -> i64 {
    sqlx::query_scalar(&format!(
        "SELECT count(*) FROM \"{target}\".ingress_messages"
    ))
    .fetch_one(pool)
    .await
    .expect("count guarded ingress messages")
}

#[cfg(feature = "test-support")]
async fn wait_for_blocking_pid(observer: &PgPool, waiter: i32, blocker: i32) {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let blocked: bool =
                sqlx::query_scalar("SELECT $1 = ANY(pg_catalog.pg_blocking_pids($2))")
                    .bind(blocker)
                    .bind(waiter)
                    .fetch_one(observer)
                    .await
                    .expect("observe blocked epoch transition");
            if blocked {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("identify row-share lock wait");
}

#[cfg(feature = "test-support")]
async fn wait_for_active_query(observer: &PgPool, marker: &str) {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let active: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_stat_activity \
                 WHERE pid <> pg_catalog.pg_backend_pid() AND state = 'active' AND query LIKE $1)",
            )
            .bind(format!("%{marker}%"))
            .fetch_one(observer)
            .await
            .expect("inspect active admission query");
            if active {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("guard query acquired its main-lane permit");
}

#[cfg(feature = "test-support")]
#[tokio::test]
async fn committed_function_attests_every_physical_connection_and_replacement() {
    let _serial = CATALOG_GRANT_LOCK.lock().await;
    let Some(url) = test_url() else { return };
    let fixture = Fixture::new(url).await;
    let config = install(
        &fixture.installer_options,
        fixture.config(),
        fixture.operation_id,
    )
    .await
    .expect("committed installer and fresh-session readback");

    // A role with schema usage but no function EXECUTE must not be able to
    // read another installation's identity through PUBLIC's default grant.
    sqlx::query(&format!(
        "GRANT USAGE ON SCHEMA {} TO {}",
        fixture.trusted, fixture.outsider
    ))
    .execute(&fixture.admin)
    .await
    .expect("outsider schema usage");
    let outsider_options = fixture.admin_options.clone().username(&fixture.outsider);
    let mut outsider = PgConnection::connect_with(&outsider_options)
        .await
        .expect("outsider login");
    let outsider_read = sqlx::query(&format!(
        "SELECT * FROM {}.read_physical_identity()",
        fixture.trusted
    ))
    .fetch_one(&mut outsider)
    .await;
    assert!(
        outsider_read.is_err(),
        "PUBLIC must have no function EXECUTE"
    );
    drop(outsider);

    let pool = attested_pool(
        fixture.runtime_options.clone(),
        config.clone(),
        2,
        Duration::from_secs(2),
    )
    .expect("pool configuration");
    let mut first = pool
        .acquire_for_test()
        .await
        .expect("first attested connection");
    let first_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *first)
        .await
        .expect("first backend PID");
    let mut second = pool
        .acquire_for_test()
        .await
        .expect("expanded attested connection");
    let second_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *second)
        .await
        .expect("second backend PID");
    assert_ne!(
        first_pid, second_pid,
        "pool expansion needs a physical connection"
    );
    drop(first);

    let terminated: bool = sqlx::query_scalar("SELECT pg_terminate_backend($1)")
        .bind(first_pid)
        .fetch_one(&fixture.admin)
        .await
        .expect("terminate one backend");
    assert!(terminated);
    let mut replacement = pool
        .acquire_for_test()
        .await
        .expect("replacement attested connection");
    let replacement_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *replacement)
        .await
        .expect("replacement backend PID");
    assert_ne!(replacement_pid, first_pid);
    assert_ne!(
        replacement_pid, second_pid,
        "surviving backend remains checked out during replacement"
    );
    drop(replacement);
    drop(second);
    pool.close().await;

    // The same check rejects a privileged login even if its DSN can reach
    // the function; configured username alone does not establish identity.
    let mut admin_connection = PgConnection::connect_with(&fixture.admin_options)
        .await
        .expect("fresh admin connection");
    assert!(attest_connection(&mut admin_connection, &config)
        .await
        .is_err());
    drop(admin_connection);

    fixture.cleanup().await;
}

#[cfg(feature = "test-support")]
#[tokio::test]
async fn wrong_identity_revoked_grant_and_spoofed_schema_never_lend_a_connection() {
    let _serial = CATALOG_GRANT_LOCK.lock().await;
    let Some(url) = test_url() else { return };
    let fixture = Fixture::new(url).await;
    let config = install(
        &fixture.installer_options,
        fixture.config(),
        fixture.operation_id,
    )
    .await
    .expect("install attestation");

    let mut wrong = fixture.lineage.clone();
    wrong.lineage_uuid = LineageUuid::new();
    let denied = attested_pool(
        fixture.runtime_options.clone(),
        fixture.with_lineage(wrong),
        1,
        Duration::from_millis(350),
    )
    .expect("wrong-lineage pool is constructible");
    assert!(
        denied.acquire_for_test().await.is_err(),
        "wrong lineage cannot be lent"
    );
    denied.close().await;

    let spoof = format!("waddle_attest_s_{}", uuid::Uuid::new_v4().simple());
    sqlx::query(&format!("CREATE SCHEMA {spoof}"))
        .execute(&fixture.admin)
        .await
        .expect("spoof schema");
    sqlx::query(&format!(
        "GRANT USAGE ON SCHEMA {spoof} TO {}",
        fixture.runtime
    ))
    .execute(&fixture.admin)
    .await
    .expect("spoof schema usage");
    sqlx::query(&format!(
        "CREATE FUNCTION {spoof}.current_schema() RETURNS text \
         LANGUAGE sql AS $$ SELECT '{}'::text $$",
        fixture.target
    ))
    .execute(&fixture.admin)
    .await
    .expect("shadow catalog current_schema");
    let spoof_url = url_with_schema(&fixture.base_url, &format!("{spoof},pg_catalog"));
    let spoof_options = PgConnectOptions::from_str(&spoof_url)
        .expect("spoof options")
        .username(&fixture.runtime);
    let mut spoof_connection = PgConnection::connect_with(&spoof_options)
        .await
        .expect("spoof connection");
    let shadowed_schema: String = sqlx::query_scalar("SELECT current_schema()::text")
        .fetch_one(&mut spoof_connection)
        .await
        .expect("unqualified function is shadowed");
    let actual_schema: String = sqlx::query_scalar("SELECT pg_catalog.current_schema()::text")
        .fetch_one(&mut spoof_connection)
        .await
        .expect("qualified catalog function");
    assert_eq!(shadowed_schema, fixture.target);
    assert_eq!(actual_schema, spoof);
    drop(spoof_connection);
    let spoofed = attested_pool(spoof_options, config.clone(), 1, Duration::from_millis(350))
        .expect("spoof pool is constructible");
    assert!(
        spoofed.acquire_for_test().await.is_err(),
        "spoofed search_path cannot be lent"
    );
    spoofed.close().await;
    sqlx::query(&format!("DROP SCHEMA {spoof} CASCADE"))
        .execute(&fixture.admin)
        .await
        .expect("drop spoof schema");

    sqlx::query(&format!(
        "REVOKE EXECUTE ON FUNCTION {}.read_physical_identity() FROM {}",
        fixture.trusted, fixture.runtime
    ))
    .execute(&fixture.admin)
    .await
    .expect("revoke runtime execution");
    let revoked = attested_pool(
        fixture.runtime_options.clone(),
        config,
        1,
        Duration::from_millis(350),
    )
    .expect("revoked pool is constructible");
    assert!(
        revoked.acquire_for_test().await.is_err(),
        "revoked function cannot be lent"
    );
    revoked.close().await;
    fixture.cleanup().await;
}

#[tokio::test]
async fn failed_install_preserves_preprovisioned_role_and_existing_function() {
    let _serial = CATALOG_GRANT_LOCK.lock().await;
    let Some(url) = test_url() else { return };
    let fixture = Fixture::new(url).await;
    sqlx::query(&format!(
        "CREATE FUNCTION {}.read_physical_identity() RETURNS integer LANGUAGE sql AS 'SELECT 42'",
        fixture.trusted
    ))
    .execute(&fixture.admin)
    .await
    .expect("pre-existing function collision");
    assert!(matches!(
        install(
            &fixture.installer_options,
            fixture.config(),
            fixture.operation_id
        )
        .await,
        Err(PhysicalAttestationError::InstallationConflict)
    ));
    let remaining: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM pg_catalog.pg_roles WHERE rolname = $1")
            .bind(&fixture.definer)
            .fetch_one(&fixture.admin)
            .await
            .expect("read role catalog after failed installer");
    assert_eq!(remaining, 1, "preprovisioned role must remain");
    let source: String = sqlx::query_scalar("SELECT p.prosrc FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace WHERE n.nspname = $1 AND p.proname = 'read_physical_identity'")
        .bind(&fixture.trusted).fetch_one(&fixture.admin).await.expect("existing function source");
    assert_eq!(source, "SELECT 42");
    fixture.cleanup().await;
}

#[tokio::test]
async fn inherited_outsider_function_grant_aborts_before_commit() {
    let _serial = CATALOG_GRANT_LOCK.lock().await;
    let Some(url) = test_url() else { return };
    let fixture = Fixture::new(url).await;
    sqlx::query(&format!(
        "ALTER DEFAULT PRIVILEGES FOR ROLE {} GRANT EXECUTE ON FUNCTIONS TO {}",
        fixture.definer, fixture.outsider
    ))
    .execute(&fixture.admin)
    .await
    .expect("seed administrator default function grant");

    let error = install(
        &fixture.installer_options,
        fixture.config(),
        fixture.operation_id,
    )
    .await
    .expect_err("outsider default grant must abort installer");
    assert!(
        matches!(&error, PhysicalAttestationError::InstallationConflict),
        "unexpected grant must be detected before COMMIT: {error:?}"
    );
    let role_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM pg_catalog.pg_roles WHERE rolname = $1")
            .bind(&fixture.definer)
            .fetch_one(&fixture.admin)
            .await
            .expect("read rolled-back role");
    let schema_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM pg_catalog.pg_namespace WHERE nspname = $1")
            .bind(&fixture.trusted)
            .fetch_one(&fixture.admin)
            .await
            .expect("read rolled-back schema");
    assert_eq!(role_count, 1, "preprovisioned definer must remain");
    assert_eq!(schema_count, 1, "preprovisioned schema must remain");
    let functions: i64 = sqlx::query_scalar("SELECT count(*) FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace n ON n.oid=p.pronamespace WHERE n.nspname=$1 AND p.proname='read_physical_identity'").bind(&fixture.trusted).fetch_one(&fixture.admin).await.expect("rolled-back function");
    assert_eq!(functions, 0);

    sqlx::query(&format!(
        "ALTER DEFAULT PRIVILEGES FOR ROLE {} REVOKE EXECUTE ON FUNCTIONS FROM {}",
        fixture.definer, fixture.outsider
    ))
    .execute(&fixture.admin)
    .await
    .expect("remove administrator default function grant");
    fixture.cleanup().await;
}

#[tokio::test]
async fn inherited_runtime_grant_option_aborts_before_commit() {
    let _serial = CATALOG_GRANT_LOCK.lock().await;
    let Some(url) = test_url() else { return };
    let fixture = Fixture::new(url).await;
    sqlx::query(&format!(
        "ALTER DEFAULT PRIVILEGES FOR ROLE {} GRANT EXECUTE ON FUNCTIONS TO {} WITH GRANT OPTION",
        fixture.definer, fixture.runtime
    ))
    .execute(&fixture.admin)
    .await
    .expect("seed runtime default grant option");

    let error = install(
        &fixture.installer_options,
        fixture.config(),
        fixture.operation_id,
    )
    .await
    .expect_err("runtime grant option must abort installer");
    assert!(
        matches!(&error, PhysicalAttestationError::InstallationConflict),
        "runtime grant option must be detected before COMMIT: {error:?}"
    );
    let role_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM pg_catalog.pg_roles WHERE rolname = $1")
            .bind(&fixture.definer)
            .fetch_one(&fixture.admin)
            .await
            .expect("read rolled-back definer role");
    assert_eq!(role_count, 1, "preprovisioned definer must remain");

    sqlx::query(&format!(
        "ALTER DEFAULT PRIVILEGES FOR ROLE {} REVOKE EXECUTE ON FUNCTIONS FROM {}",
        fixture.definer, fixture.runtime
    ))
    .execute(&fixture.admin)
    .await
    .expect("remove runtime default grant option");
    fixture.cleanup().await;
}

#[tokio::test]
async fn same_operation_retry_verifies_committed_install_and_rejects_conflicts() {
    let _serial = CATALOG_GRANT_LOCK.lock().await;
    let Some(url) = test_url() else { return };
    let fixture = Fixture::new(url).await;
    let release_original = std::sync::Arc::new(tokio::sync::Notify::new());
    let gate = release_original.clone();
    let original_options = fixture.installer_options.clone();
    let original_config = fixture.config();
    let original_id = fixture.operation_id;
    let original = tokio::spawn(async move {
        gate.notified().await;
        install(&original_options, original_config, original_id).await
    });
    assert_eq!(
        inspect_installation(
            &fixture.installer_options,
            &fixture.config(),
            fixture.operation_id
        )
        .await
        .expect("inspect absent installation"),
        InstallationStatus::Indeterminate
    );
    install(
        &fixture.installer_options,
        fixture.config(),
        fixture.operation_id,
    )
    .await
    .expect("install with restricted login");
    release_original.notify_one();
    original
        .await
        .expect("join delayed original request")
        .expect("delayed same-ID original must verify and converge");
    assert_eq!(
        inspect_installation(
            &fixture.installer_options,
            &fixture.config(),
            fixture.operation_id
        )
        .await
        .expect("inspect committed installation"),
        InstallationStatus::Committed
    );
    install(
        &fixture.installer_options,
        fixture.config(),
        fixture.operation_id,
    )
    .await
    .expect("same operation retries without replacement");
    sqlx::query(&format!(
        "ALTER FUNCTION {}.read_physical_identity() SET statement_timeout = '1s'",
        fixture.trusted
    ))
    .execute(&fixture.admin)
    .await
    .expect("add unexpected function setting");
    assert!(matches!(
        inspect_installation(
            &fixture.installer_options,
            &fixture.config(),
            fixture.operation_id
        )
        .await,
        Err(PhysicalAttestationError::InstallationConflict)
    ));
    sqlx::query(&format!(
        "ALTER FUNCTION {}.read_physical_identity() RESET statement_timeout",
        fixture.trusted
    ))
    .execute(&fixture.admin)
    .await
    .expect("restore exact function settings");
    let other = uuid::Uuid::new_v4();
    assert!(matches!(
        install(&fixture.installer_options, fixture.config(), other).await,
        Err(PhysicalAttestationError::InstallationConflict)
    ));
    assert!(matches!(
        inspect_installation(&fixture.installer_options, &fixture.config(), other).await,
        Err(PhysicalAttestationError::InstallationConflict)
    ));
    let mut different_lineage = fixture.lineage.clone();
    different_lineage.deployment_uuid = DeploymentUuid(uuid::Uuid::new_v4());
    assert!(matches!(
        install(
            &fixture.installer_options,
            fixture.with_lineage(different_lineage),
            fixture.operation_id
        )
        .await,
        Err(PhysicalAttestationError::Mismatch {
            field: "deployment UUID"
        })
    ));
    assert!(matches!(
        install(
            &fixture.admin_options,
            fixture.config(),
            fixture.operation_id
        )
        .await,
        Err(PhysicalAttestationError::WrongInstallerLogin)
    ));
    fixture.cleanup().await;
}

#[tokio::test]
async fn role_graph_and_effective_privilege_drift_abort_before_install() {
    let _serial = CATALOG_GRANT_LOCK.lock().await;
    let Some(url) = test_url() else { return };
    let fixture = Fixture::new(url).await;
    let startup_role = fixture
        .installer_options
        .clone()
        .options([("role", fixture.definer.as_str())]);
    assert!(matches!(
        install(&startup_role, fixture.config(), fixture.operation_id).await,
        Err(PhysicalAttestationError::Mismatch {
            field: "installer login/session role"
        })
    ));
    sqlx::query(&format!(
        "GRANT {} TO {}",
        fixture.runtime, fixture.outsider
    ))
    .execute(&fixture.admin)
    .await
    .expect("make outsider a runtime member");
    assert!(matches!(
        install(
            &fixture.installer_options,
            fixture.config(),
            fixture.operation_id
        )
        .await,
        Err(PhysicalAttestationError::Mismatch {
            field: "role membership"
        })
    ));
    sqlx::query(&format!(
        "REVOKE {} FROM {}",
        fixture.runtime, fixture.outsider
    ))
    .execute(&fixture.admin)
    .await
    .expect("revoke outsider membership");
    sqlx::query(&format!(
        "GRANT {} TO {}",
        fixture.definer, fixture.outsider
    ))
    .execute(&fixture.admin)
    .await
    .expect("grant intermediary definer membership");
    sqlx::query(&format!(
        "GRANT {} TO {}",
        fixture.outsider, fixture.runtime
    ))
    .execute(&fixture.admin)
    .await
    .expect("grant runtime intermediary membership");
    assert!(matches!(
        install(
            &fixture.installer_options,
            fixture.config(),
            fixture.operation_id
        )
        .await,
        Err(PhysicalAttestationError::Mismatch {
            field: "role membership"
        })
    ));
    sqlx::query(&format!(
        "REVOKE {} FROM {}",
        fixture.outsider, fixture.runtime
    ))
    .execute(&fixture.admin)
    .await
    .expect("revoke runtime intermediary");
    sqlx::query(&format!(
        "REVOKE {} FROM {}",
        fixture.definer, fixture.outsider
    ))
    .execute(&fixture.admin)
    .await
    .expect("revoke intermediary definer");
    sqlx::query(&format!(
        "GRANT UPDATE(lineage_uuid) ON {}._lineage TO {}",
        fixture.target, fixture.runtime
    ))
    .execute(&fixture.admin)
    .await
    .expect("grant a single lineage column");
    assert!(matches!(
        install(
            &fixture.installer_options,
            fixture.config(),
            fixture.operation_id
        )
        .await,
        Err(PhysicalAttestationError::Mismatch {
            field: "runtime lineage modification privileges"
        })
    ));
    sqlx::query(&format!(
        "REVOKE UPDATE(lineage_uuid) ON {}._lineage FROM {}",
        fixture.target, fixture.runtime
    ))
    .execute(&fixture.admin)
    .await
    .expect("revoke lineage column");
    sqlx::query(&format!(
        "GRANT TEMPORARY ON DATABASE {} TO {}",
        fixture.database_name, fixture.runtime
    ))
    .execute(&fixture.admin)
    .await
    .expect("grant TEMP to runtime");
    assert!(matches!(
        install(
            &fixture.installer_options,
            fixture.config(),
            fixture.operation_id
        )
        .await,
        Err(PhysicalAttestationError::Mismatch {
            field: "installer, runtime or definer CREATE/TEMP"
        })
    ));
    sqlx::query(&format!(
        "REVOKE TEMPORARY ON DATABASE {} FROM {}",
        fixture.database_name, fixture.runtime
    ))
    .execute(&fixture.admin)
    .await
    .expect("revoke TEMP");
    sqlx::query(&format!(
        "GRANT EXECUTE ON FUNCTION pg_catalog.pg_control_system() TO {}",
        fixture.runtime
    ))
    .execute(&fixture.admin)
    .await
    .expect("grant runtime direct control access");
    assert!(matches!(
        install(
            &fixture.installer_options,
            fixture.config(),
            fixture.operation_id
        )
        .await,
        Err(PhysicalAttestationError::Mismatch {
            field: "runtime control function privileges"
        })
    ));
    sqlx::query(&format!(
        "REVOKE EXECUTE ON FUNCTION pg_catalog.pg_control_system() FROM {}",
        fixture.runtime
    ))
    .execute(&fixture.admin)
    .await
    .expect("revoke runtime direct control access");
    let functions: i64 = sqlx::query_scalar("SELECT count(*) FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace n ON n.oid=p.pronamespace WHERE n.nspname=$1 AND p.proname='read_physical_identity'")
        .bind(&fixture.trusted).fetch_one(&fixture.admin).await.expect("function count");
    assert_eq!(
        functions, 0,
        "failed prerequisite audits cannot install a function"
    );
    fixture.cleanup().await;
}

#[tokio::test]
async fn spoofed_existing_function_is_rejected_without_invocation() {
    let _serial = CATALOG_GRANT_LOCK.lock().await;
    let Some(url) = test_url() else { return };
    let fixture = Fixture::new(url).await;
    install(
        &fixture.installer_options,
        fixture.config(),
        fixture.operation_id,
    )
    .await
    .expect("install original function");
    sqlx::query(&format!(
        "CREATE TABLE {}.invocation_probe (id int)",
        fixture.trusted
    ))
    .execute(&fixture.admin)
    .await
    .expect("create probe");
    sqlx::query(&format!(
        "ALTER TABLE {}.invocation_probe OWNER TO {}",
        fixture.trusted, fixture.definer
    ))
    .execute(&fixture.admin)
    .await
    .expect("give definer probe");
    let malicious = format!(
        r#"CREATE OR REPLACE FUNCTION {}.read_physical_identity()
RETURNS TABLE (
    lineage_uuid text, deployment_uuid text,
    stored_system_identifier text, stored_database_oid text, stored_database_name text,
    stored_schema_oid text, stored_schema_name text,
    live_system_identifier text, live_database_oid text, live_database_name text,
    live_schema_oid text, live_schema_name text,
    stored_lineage_format bigint
)
LANGUAGE sql VOLATILE SECURITY DEFINER SET search_path = pg_catalog, pg_temp
AS $malicious$ INSERT INTO {}.invocation_probe VALUES (1)
RETURNING 'x'::text, 'x'::text, 'x'::text, 'x'::text, 'x'::text, 'x'::text,
          'x'::text, 'x'::text, 'x'::text, 'x'::text, 'x'::text, 'x'::text,
          1::bigint $malicious$"#,
        fixture.trusted, fixture.trusted
    );
    sqlx::query(&malicious)
        .execute(&fixture.admin)
        .await
        .expect("replace body while preserving comment and ACL");
    assert!(matches!(
        inspect_installation(
            &fixture.installer_options,
            &fixture.config(),
            fixture.operation_id
        )
        .await,
        Err(PhysicalAttestationError::InstallationConflict)
    ));
    let calls: i64 = sqlx::query_scalar(&format!(
        "SELECT count(*) FROM {}.invocation_probe",
        fixture.trusted
    ))
    .fetch_one(&fixture.admin)
    .await
    .expect("probe count");
    assert_eq!(calls, 0, "the unverified definer function must not execute");
    fixture.cleanup().await;
}

#[tokio::test]
async fn same_id_installers_with_repeatable_read_default_converge_after_lock_wait() {
    let _serial = CATALOG_GRANT_LOCK.lock().await;
    let Some(url) = test_url() else { return };
    let fixture = Fixture::new(url).await;
    sqlx::query(&format!(
        "ALTER ROLE {} IN DATABASE {} SET default_transaction_isolation = 'repeatable read'",
        fixture.installer, fixture.database_name
    ))
    .execute(&fixture.admin)
    .await
    .expect("set installer RR default");
    let mut blocker = PgConnection::connect_with(&fixture.admin_options)
        .await
        .expect("blocker");
    sqlx::query("BEGIN")
        .execute(&mut blocker)
        .await
        .expect("begin blocker");
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(6_841_445_497_037_937_993_i64)
        .execute(&mut blocker)
        .await
        .expect("hold lineage lock");
    let prefix = format!("attestor_race_{}", uuid::Uuid::new_v4().simple());
    let first_name = format!("{prefix}_a");
    let second_name = format!("{prefix}_b");
    let first_options = fixture
        .installer_options
        .clone()
        .application_name(&first_name);
    let second_options = fixture
        .installer_options
        .clone()
        .application_name(&second_name);
    let first_config = fixture.config();
    let second_config = fixture.config();
    let operation = fixture.operation_id;
    let first = tokio::spawn(async move { install(&first_options, first_config, operation).await });
    let second =
        tokio::spawn(async move { install(&second_options, second_config, operation).await });
    tokio::time::timeout(Duration::from_secs(4), async {
        let mut seen = [false, false];
        loop {
            let names: Vec<String> = sqlx::query_scalar("SELECT application_name FROM pg_catalog.pg_stat_activity WHERE application_name = ANY($1) AND query LIKE '%pg_try_advisory_xact_lock%'")
                .bind(vec![first_name.clone(), second_name.clone()])
                .fetch_all(&fixture.admin).await.expect("observe retrying installers");
            seen[0] |= names.contains(&first_name);
            seen[1] |= names.contains(&second_name);
            if seen.into_iter().all(|value| value) { break; }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }).await.expect("both installers must attempt before release");
    sqlx::query("COMMIT")
        .execute(&mut blocker)
        .await
        .expect("release lineage lock");
    first
        .await
        .expect("join first installer")
        .expect("first same-ID install");
    second
        .await
        .expect("join second installer")
        .expect("second same-ID retry");
    assert_eq!(
        inspect_installation(&fixture.installer_options, &fixture.config(), operation)
            .await
            .expect("read installation"),
        InstallationStatus::Committed
    );
    drop(blocker);
    fixture.cleanup().await;
}

async fn lose_commit_reply_proxy(
    listener: tokio::net::TcpListener,
    target: PgConnectOptions,
    reply_held: std::sync::Arc<tokio::sync::Notify>,
    disconnect: std::sync::Arc<tokio::sync::Notify>,
) -> std::io::Result<()> {
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (client, _) = listener.accept().await?;
    let server = postgres_proxy::connect_local_postgres(&target).await?;
    let (mut client_read, mut client_write) = client.into_split();
    let (mut server_read, mut server_write) = tokio::io::split(server);
    let hold = std::sync::Arc::new(AtomicBool::new(false));
    let on_commit = hold.clone();
    let upstream = async move {
        let mut buffer = [0_u8; 8192];
        let mut tail = Vec::new();
        loop {
            let count = client_read.read(&mut buffer).await?;
            if count == 0 {
                return Ok::<(), std::io::Error>(());
            }
            let mut scan = tail;
            scan.extend_from_slice(&buffer[..count]);
            if scan
                .windows(b"COMMIT\0".len())
                .any(|part| part == b"COMMIT\0")
            {
                on_commit.store(true, Ordering::SeqCst);
            }
            server_write.write_all(&buffer[..count]).await?;
            tail = scan[scan.len().saturating_sub(b"COMMIT\0".len() - 1)..].to_vec();
        }
    };
    let downstream = async move {
        let mut buffer = [0_u8; 8192];
        loop {
            let count = server_read.read(&mut buffer).await?;
            if count == 0 {
                return Ok::<(), std::io::Error>(());
            }
            if hold.load(Ordering::SeqCst) {
                reply_held.notify_one();
                disconnect.notified().await;
                // Drop both socket halves without forwarding COMMIT's reply.
                return Ok(());
            }
            client_write.write_all(&buffer[..count]).await?;
        }
    };
    tokio::select! { result = upstream => result, result = downstream => result }
}

#[tokio::test]
async fn lost_commit_ack_resolves_by_fresh_exact_operation_readback() {
    let _serial = CATALOG_GRANT_LOCK.lock().await;
    let Some(url) = test_url() else { return };
    let fixture = Fixture::new(url).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind local proxy");
    let port = listener.local_addr().expect("proxy address").port();
    let reply_held = std::sync::Arc::new(tokio::sync::Notify::new());
    let disconnect = std::sync::Arc::new(tokio::sync::Notify::new());
    let proxy = tokio::spawn(lose_commit_reply_proxy(
        listener,
        fixture.admin_options.clone(),
        reply_held.clone(),
        disconnect.clone(),
    ));
    let mut proxy_url =
        postgres_proxy::local_proxy_url(&fixture.base_url, port).expect("proxy URL");
    let retained: Vec<_> = proxy_url
        .query_pairs()
        .filter(|(key, _)| !matches!(key.as_ref(), "sslmode" | "user" | "options"))
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    proxy_url
        .query_pairs_mut()
        .clear()
        .extend_pairs(retained.iter().map(|(key, value)| (key, value)))
        .append_pair("user", &fixture.installer)
        .append_pair("sslmode", "disable")
        .append_pair("options", &format!("-c search_path={}", fixture.target));
    let options = PgConnectOptions::from_str(proxy_url.as_str()).expect("proxy installer options");
    let config = fixture.config();
    let operation = fixture.operation_id;
    let pending = tokio::spawn(async move { install(&options, config, operation).await });
    tokio::time::timeout(Duration::from_secs(5), reply_held.notified())
        .await
        .expect("hold COMMIT acknowledgement");
    let observed: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace WHERE n.nspname = $1 AND p.proname = 'read_physical_identity' AND pg_catalog.obj_description(p.oid, 'pg_proc') LIKE $2)")
        .bind(&fixture.trusted).bind(format!("waddle-attestation-v1:{}:%", operation))
        .fetch_one(&fixture.admin).await.expect("observe committed operation marker");
    assert!(
        observed,
        "server must commit before acknowledgement is lost"
    );
    disconnect.notify_one();
    proxy.await.expect("join proxy").expect("proxy I/O");
    assert!(matches!(pending.await.expect("join installer"),
        Err(PhysicalAttestationError::CommitUnknown { operation_id }) if operation_id == operation));
    assert_eq!(
        inspect_installation(&fixture.installer_options, &fixture.config(), operation)
            .await
            .expect("fresh exact readback"),
        InstallationStatus::Committed
    );
    install(&fixture.installer_options, fixture.config(), operation)
        .await
        .expect("same-ID retry resolves final state");
    fixture.cleanup().await;
}

#[tokio::test]
async fn cancelled_lock_wait_is_indeterminate_and_same_id_retry_converges() {
    let _serial = CATALOG_GRANT_LOCK.lock().await;
    let Some(url) = test_url() else { return };
    let fixture = Fixture::new(url).await;
    let mut blocker = PgConnection::connect_with(&fixture.admin_options)
        .await
        .expect("blocker");
    sqlx::query("BEGIN")
        .execute(&mut blocker)
        .await
        .expect("begin blocker");
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(6_841_445_497_037_937_993_i64)
        .execute(&mut blocker)
        .await
        .expect("hold lineage lock");
    let application = format!("attestor_cancel_{}", uuid::Uuid::new_v4().simple());
    let options = fixture
        .installer_options
        .clone()
        .application_name(&application);
    let config = fixture.config();
    let operation = fixture.operation_id;
    let pending = tokio::spawn(async move { install(&options, config, operation).await });
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            let active: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_catalog.pg_stat_activity WHERE application_name=$1 AND query LIKE '%pg_try_advisory_xact_lock%')")
                .bind(&application).fetch_one(&fixture.admin).await.expect("observe retrying installer");
            if active { break; }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }).await.expect("installer must attempt before cancellation");
    pending.abort();
    assert!(pending
        .await
        .expect_err("installer task cancelled")
        .is_cancelled());
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            let active: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_catalog.pg_stat_activity WHERE application_name=$1)")
                .bind(&application).fetch_one(&fixture.admin).await.expect("check cancelled backend");
            if !active { break; }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.expect("cancelled installer backend must terminate");
    sqlx::query("COMMIT")
        .execute(&mut blocker)
        .await
        .expect("release blocker");
    assert_eq!(
        inspect_installation(&fixture.installer_options, &fixture.config(), operation)
            .await
            .expect("inspect after cancellation"),
        InstallationStatus::Indeterminate
    );
    install(&fixture.installer_options, fixture.config(), operation)
        .await
        .expect("same-ID retry");
    assert_eq!(
        inspect_installation(&fixture.installer_options, &fixture.config(), operation)
            .await
            .expect("inspect retry"),
        InstallationStatus::Committed
    );
    drop(blocker);
    fixture.cleanup().await;
}

#[tokio::test]
async fn installer_direct_privilege_drift_aborts_before_install() {
    let _serial = CATALOG_GRANT_LOCK.lock().await;
    let Some(url) = test_url() else { return };
    let fixture = Fixture::new(url).await;
    let checks = [
        (
            format!(
                "GRANT UPDATE(lineage_uuid) ON {}._lineage TO {}",
                fixture.target, fixture.installer
            ),
            format!(
                "REVOKE UPDATE(lineage_uuid) ON {}._lineage FROM {}",
                fixture.target, fixture.installer
            ),
            "installer lineage modification privileges",
        ),
        (
            format!(
                "GRANT DELETE ON {}._lineage TO {}",
                fixture.target, fixture.installer
            ),
            format!(
                "REVOKE DELETE ON {}._lineage FROM {}",
                fixture.target, fixture.installer
            ),
            "installer lineage modification privileges",
        ),
        (
            format!(
                "GRANT CREATE ON SCHEMA {} TO {}",
                fixture.target, fixture.installer
            ),
            format!(
                "REVOKE CREATE ON SCHEMA {} FROM {}",
                fixture.target, fixture.installer
            ),
            "installer, runtime or definer CREATE/TEMP",
        ),
        (
            format!(
                "GRANT CREATE ON DATABASE {} TO {}",
                fixture.database_name, fixture.installer
            ),
            format!(
                "REVOKE CREATE ON DATABASE {} FROM {}",
                fixture.database_name, fixture.installer
            ),
            "installer, runtime or definer CREATE/TEMP",
        ),
        (
            format!(
                "GRANT TEMPORARY ON DATABASE {} TO {}",
                fixture.database_name, fixture.installer
            ),
            format!(
                "REVOKE TEMPORARY ON DATABASE {} FROM {}",
                fixture.database_name, fixture.installer
            ),
            "installer, runtime or definer CREATE/TEMP",
        ),
        (
            format!(
                "GRANT EXECUTE ON FUNCTION pg_catalog.pg_control_system() TO {}",
                fixture.installer
            ),
            format!(
                "REVOKE EXECUTE ON FUNCTION pg_catalog.pg_control_system() FROM {}",
                fixture.installer
            ),
            "installer control function privileges",
        ),
    ];
    for (grant, revoke, expected) in checks {
        sqlx::query(&grant)
            .execute(&fixture.admin)
            .await
            .expect("grant unexpected installer privilege");
        match install(
            &fixture.installer_options,
            fixture.config(),
            fixture.operation_id,
        )
        .await
        {
            Err(PhysicalAttestationError::Mismatch { field }) => assert_eq!(field, expected),
            result => panic!("unexpected installer privilege was not rejected: {result:?}"),
        }
        sqlx::query(&revoke)
            .execute(&fixture.admin)
            .await
            .expect("revoke unexpected installer privilege");
    }
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace n ON n.oid=p.pronamespace WHERE n.nspname=$1 AND p.proname='read_physical_identity'")
        .bind(&fixture.trusted).fetch_one(&fixture.admin).await.expect("function count");
    assert_eq!(
        count, 0,
        "privilege drift must fail before function creation"
    );
    fixture.cleanup().await;
}

#[tokio::test]
async fn installer_lock_timeout_reports_indeterminate_without_mutation() {
    let _serial = CATALOG_GRANT_LOCK.lock().await;
    let Some(url) = test_url() else { return };
    let fixture = Fixture::new(url).await;
    let mut blocker = PgConnection::connect_with(&fixture.admin_options)
        .await
        .expect("blocker");
    sqlx::query("BEGIN")
        .execute(&mut blocker)
        .await
        .expect("begin blocker");
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(6_841_445_497_037_937_993_i64)
        .execute(&mut blocker)
        .await
        .expect("hold lineage lock");
    assert!(matches!(
        install(
            &fixture.installer_options,
            fixture.config(),
            fixture.operation_id
        )
        .await,
        Err(PhysicalAttestationError::InstallationIndeterminate)
    ));
    sqlx::query("COMMIT")
        .execute(&mut blocker)
        .await
        .expect("release blocker");
    assert_eq!(
        inspect_installation(
            &fixture.installer_options,
            &fixture.config(),
            fixture.operation_id
        )
        .await
        .expect("inspect after timeout"),
        InstallationStatus::Indeterminate
    );
    drop(blocker);
    fixture.cleanup().await;
}

#[cfg(feature = "test-support")]
#[tokio::test]
async fn full_identity_writer_preserves_v1009_candidate_and_temp_shadow_contracts() {
    let _serial = CATALOG_GRANT_LOCK.lock().await;
    let Some(url) = test_url() else { return };
    let fixture = Fixture::new(url).await;
    let (_boundary_url, config) = prepare_attested_writer_fixture(&fixture).await;
    let pool = attested_pool(
        fixture.runtime_options.clone(),
        config,
        1,
        Duration::from_secs(2),
    )
    .expect("attested runtime pool");
    let mut connection = pool
        .acquire_for_test()
        .await
        .expect("attested runtime connection");
    let setup_pid: i32 = sqlx::query_scalar("SELECT pg_catalog.pg_backend_pid()")
        .fetch_one(&mut *connection)
        .await
        .expect("runtime backend PID");
    let system_identifier_privilege: bool = sqlx::query_scalar(
        "SELECT pg_catalog.has_function_privilege(current_user, 'pg_catalog.pg_control_system()', 'EXECUTE')",
    )
    .fetch_one(&mut *connection)
    .await
    .expect("inspect runtime system-identifier privilege");
    assert!(
        !system_identifier_privilege,
        "runtime attestation must use the trusted definer, not pg_control_system privilege"
    );
    let current_schema: String = sqlx::query_scalar("SELECT pg_catalog.current_schema()")
        .fetch_one(&mut *connection)
        .await
        .expect("active runtime schema");
    assert_eq!(current_schema, fixture.target);
    set_runtime_temp_privilege(&fixture, true).await;
    sqlx::query(
        "CREATE TEMP TABLE ingress_protocol_epoch (id INTEGER PRIMARY KEY, epoch BIGINT NOT NULL)",
    )
    .execute(&mut *connection)
    .await
    .expect("create temporary epoch shadow");
    sqlx::query("INSERT INTO pg_temp.ingress_protocol_epoch (id, epoch) VALUES (1, 1)")
        .execute(&mut *connection)
        .await
        .expect("seed hostile temporary epoch shadow");
    sqlx::query(&format!("SET search_path TO \"{}\"", fixture.target))
        .execute(&mut *connection)
        .await
        .expect("restore configured schema-only path to expose implicit TEMP lookup");
    let shadow_schema: String = sqlx::query_scalar(
        "SELECT n.nspname FROM pg_catalog.pg_class c \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         WHERE c.oid = pg_catalog.to_regclass('ingress_protocol_epoch')",
    )
    .fetch_one(&mut *connection)
    .await
    .expect("resolve temporary relation shadow");
    assert!(shadow_schema.starts_with("pg_temp_"));
    set_runtime_temp_privilege(&fixture, false).await;
    connection.return_to_pool().await;

    let database = waddle_server::test_support::database_from_attested_postgres_pool(
        "full-identity-writer",
        pool,
    );
    let writer_admin = PgPool::connect_with(fixture.admin_options.clone())
        .await
        .expect("schema-qualified writer observer");
    let normalized_guard = database.guard().await.expect("normalized attested guard");
    let mut normalized_rows = normalized_guard
        .query(
            "SELECT pg_catalog.pg_backend_pid(), pg_catalog.current_schema()::text, \
             pg_catalog.array_to_string( \
                 pg_catalog.current_schemas(false), ','\
             ), pg_catalog.to_regclass('pg_temp.ingress_protocol_epoch') IS NULL",
            (),
        )
        .await
        .expect("inspect reused normalized session");
    let normalized_row = normalized_rows
        .next()
        .await
        .expect("read normalized session")
        .expect("normalized session row");
    let normalized_pid: i32 = normalized_row.get(0).expect("normalized backend PID");
    let normalized_schema: String = normalized_row.get(1).expect("normalized schema");
    let normalized_path: String = normalized_row.get(2).expect("normalized path");
    let normalized_schemas: Vec<&str> = normalized_path.split(',').collect();
    let temp_epoch_cleared: bool = normalized_row.get(3).expect("TEMP epoch cleanup");
    assert_eq!(
        normalized_pid, setup_pid,
        "reused the same physical session"
    );
    assert_eq!(normalized_schema, fixture.target);
    assert_eq!(normalized_schemas.first(), Some(&fixture.target.as_str()));
    assert!(normalized_schemas.len() <= 2);
    assert!(normalized_schemas
        .get(1)
        .is_none_or(|schema| schema.starts_with("pg_temp_")));
    assert!(
        temp_epoch_cleared,
        "checkout discards the retained epoch shadow"
    );
    drop(normalized_rows);
    drop(normalized_guard);

    // The dark UoW still holds V1009's row-share lock until commit. An epoch
    // transition cannot pass the writer while it owns that lock.
    let lineage = LineageConfig {
        deployment_uuid: Some(fixture.lineage.deployment_uuid),
        action: None,
    };
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let held_database = database.clone();
    let held_lineage = lineage.clone();
    let held_writer = tokio::spawn(async move {
        waddle_server::test_support::hold_attested_uow_epoch_lock(
            held_database,
            held_lineage,
            ready_tx,
            release_rx,
        )
        .await
    });
    let readiness = tokio::time::timeout(Duration::from_secs(5), ready_rx)
        .await
        .expect("attested writer acquired epoch");
    let writer_pid = match readiness {
        Ok(pid) => pid,
        Err(_) => {
            let result = held_writer.await;
            panic!("attested UoW failed before readiness: {result:?}");
        }
    };
    let epoch_relation = format!("\"{}\".ingress_protocol_epoch", fixture.target);
    let row_share_held: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM pg_catalog.pg_locks \
         WHERE pid = $1 AND relation = pg_catalog.to_regclass($2) \
           AND mode = 'RowShareLock' AND granted)",
    )
    .bind(writer_pid)
    .bind(&epoch_relation)
    .fetch_one(&writer_admin)
    .await
    .expect("inspect V1009 row-share lock");
    assert!(row_share_held, "dark writer retains V1009's epoch row lock");

    let mut transition = PgConnection::connect_with(&fixture.admin_options)
        .await
        .expect("epoch transition connection");
    sqlx::query("BEGIN")
        .execute(&mut transition)
        .await
        .expect("begin epoch transition");
    let transition_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut transition)
        .await
        .expect("transition backend PID");
    let transition_target = fixture.target.clone();
    let transition_task = tokio::spawn(async move {
        sqlx::query(&format!(
            "UPDATE \"{transition_target}\".ingress_protocol_epoch \
             SET epoch = 1, activated_at = now(), lineage_uuid = $1::uuid WHERE id = 1"
        ))
        .bind(uuid::Uuid::new_v4())
        .execute(&mut transition)
        .await
        .expect("transition waits for the attested writer");
        sqlx::query("ROLLBACK")
            .execute(&mut transition)
            .await
            .expect("roll back epoch transition");
    });
    wait_for_blocking_pid(&writer_admin, transition_pid, writer_pid).await;
    release_tx.send(()).expect("release epoch-lock writer");
    held_writer
        .await
        .expect("join held writer")
        .expect("commit held attested UoW");
    transition_task.await.expect("join transition waiter");
    let live_epoch: i64 = sqlx::query_scalar(&format!(
        "SELECT epoch FROM \"{}\".ingress_protocol_epoch WHERE id = 1",
        fixture.target
    ))
    .fetch_one(&writer_admin)
    .await
    .expect("read rolled-back transition");
    assert_eq!(live_epoch, 0);

    sqlx::raw_sql(include_str!(
        "../../src/db/migrations/owner/ingress_epoch_relation_guard_candidate.sql"
    ))
    .execute(&writer_admin)
    .await
    .expect("install unregistered candidate relation guard");
    let count_before = ingress_message_count(&writer_admin, &fixture.target).await;
    assert!(
        waddle_server::test_support::legacy_ingress_candidate_write(
            &database,
            uuid::Uuid::new_v4()
        )
        .await
        .is_err(),
        "legacy writer without the schema prelock is rejected"
    );
    assert_eq!(
        ingress_message_count(&writer_admin, &fixture.target).await,
        count_before,
        "legacy writer failure happens before application DML"
    );

    waddle_server::test_support::attested_raw_ingress_candidate_write(
        &database,
        &database,
        uuid::Uuid::new_v4(),
    )
    .await
    .expect("full-identity raw writer passes V1009 and candidate guard");
    waddle_server::test_support::attested_uow_candidate_write(
        &database,
        lineage,
        uuid::Uuid::new_v4(),
    )
    .await
    .expect("full-identity UoW passes V1009 and candidate guard");
    waddle_server::test_support::attested_substrate_candidate_write(
        &database,
        uuid::Uuid::new_v4(),
    )
    .await
    .expect("full-identity substrate writer passes candidate guard");
    assert_eq!(
        ingress_message_count(&writer_admin, &fixture.target).await,
        count_before + 3,
        "checkout clears the TEMP epoch shadow before writer DML"
    );

    assert!(
        waddle_server::test_support::attested_raw_candidate_write_with_epoch(
            &database,
            &database,
            uuid::Uuid::new_v4(),
            "1",
        )
        .await
        .is_err(),
        "candidate rejects a stale transaction-local epoch proof"
    );
    assert_eq!(
        ingress_message_count(&writer_admin, &fixture.target).await,
        count_before + 3,
        "wrong proof is rejected before application DML"
    );

    drop(database);
    writer_admin.close().await;
    fixture.cleanup().await;
}

#[cfg(feature = "test-support")]
#[tokio::test]
async fn full_identity_writer_fails_closed_for_database_schema_pool_and_attestor_drift() {
    let _serial = CATALOG_GRANT_LOCK.lock().await;
    let Some(url) = test_url() else { return };
    let fixture = Fixture::new(url.clone()).await;
    let (boundary_url, config) = prepare_attested_writer_fixture(&fixture).await;
    let writer_admin = PgPool::connect_with(fixture.admin_options.clone())
        .await
        .expect("schema-qualified writer observer");
    sqlx::raw_sql(include_str!(
        "../../src/db/migrations/owner/ingress_epoch_relation_guard_candidate.sql"
    ))
    .execute(&writer_admin)
    .await
    .expect("install candidate relation guard");
    let count_before = ingress_message_count(&writer_admin, &fixture.target).await;

    let pool = attested_pool(
        fixture.runtime_options.clone(),
        config.clone(),
        1,
        Duration::from_secs(2),
    )
    .expect("attested runtime pool");
    let database = waddle_server::test_support::database_from_attested_postgres_pool(
        "full-identity-writer-fail-closed",
        pool,
    );

    let ordinary_pool = PgPool::connect_with(fixture.runtime_options.clone())
        .await
        .expect("ordinary runtime pool to the same database");
    let ordinary_database = waddle_server::test_support::database_from_unattested_postgres_pool(
        "same-database-wrong-pool",
        ordinary_pool,
    );
    assert!(
        waddle_server::test_support::attested_raw_ingress_candidate_write(
            &ordinary_database,
            &database,
            uuid::Uuid::new_v4(),
        )
        .await
        .is_err(),
        "capability from another pool cannot authorize a writer"
    );

    let mut wrong_schema_lineage = fixture.lineage.clone();
    wrong_schema_lineage
        .postgres_identity
        .as_mut()
        .expect("PostgreSQL lineage")
        .schema
        .oid ^= 1;
    let wrong_schema_config = fixture.with_lineage(wrong_schema_lineage);
    let wrong_schema_pool = attested_pool(
        fixture.runtime_options.clone(),
        wrong_schema_config,
        1,
        Duration::from_secs(2),
    )
    .expect("schema-mismatched attested pool constructor");
    let wrong_schema_database = waddle_server::test_support::database_from_attested_postgres_pool(
        "wrong-schema-identity",
        wrong_schema_pool,
    );
    assert!(
        waddle_server::test_support::attested_raw_ingress_candidate_write(
            &wrong_schema_database,
            &wrong_schema_database,
            uuid::Uuid::new_v4(),
        )
        .await
        .is_err(),
        "schema OID drift fails physical attestation before DML"
    );

    let hostile_schema = format!("waddle_attest_hostile_{}", uuid::Uuid::new_v4().simple());
    sqlx::query(&format!("CREATE SCHEMA {hostile_schema}"))
        .execute(&writer_admin)
        .await
        .expect("create hostile search-path schema");
    sqlx::query(&format!(
        "GRANT USAGE ON SCHEMA {hostile_schema} TO {}",
        fixture.runtime
    ))
    .execute(&writer_admin)
    .await
    .expect("runtime can see hostile search-path schema");
    let hostile_url = url_with_search_path(
        &boundary_url,
        &format!("{hostile_schema},{}", fixture.target),
    );
    let hostile_options = PgConnectOptions::from_str(&hostile_url)
        .expect("hostile search-path options")
        .username(&fixture.runtime);
    let hostile_pool = attested_pool(hostile_options, config.clone(), 1, Duration::from_secs(2))
        .expect("hostile-path pool is refused only when physically checked");
    let hostile_database = waddle_server::test_support::database_from_attested_postgres_pool(
        "hostile-search-path",
        hostile_pool,
    );
    assert!(
        waddle_server::test_support::attested_raw_ingress_candidate_write(
            &hostile_database,
            &hostile_database,
            uuid::Uuid::new_v4(),
        )
        .await
        .is_err(),
        "poisoned current_schema fails closed before DML"
    );

    // Provision a second, fully valid identity so the attestation reaches the
    // trusted function and rejects the connected database by its live name,
    // rather than failing early because its schema or function is absent.
    let wrong_database_fixture = Fixture::new(url.clone()).await;
    let _ = prepare_attested_writer_fixture(&wrong_database_fixture).await;
    sqlx::raw_sql(include_str!(
        "../../src/db/migrations/owner/ingress_epoch_relation_guard_candidate.sql"
    ))
    .execute(&wrong_database_fixture.admin)
    .await
    .expect("install candidate guard in wrong-database fixture");
    let wrong_database_count = ingress_message_count(
        &wrong_database_fixture.admin,
        &wrong_database_fixture.target,
    )
    .await;
    let mut expected_original_database = wrong_database_fixture.lineage.clone();
    expected_original_database
        .postgres_identity
        .as_mut()
        .expect("wrong fixture PostgreSQL identity")
        .database
        .name = PgDatabaseName(fixture.database_name.clone());
    let wrong_database_identity_config =
        wrong_database_fixture.with_lineage(expected_original_database);
    let wrong_database_options = wrong_database_fixture.runtime_options.clone();
    let wrong_database_pool = attested_pool(
        wrong_database_options,
        wrong_database_identity_config,
        1,
        Duration::from_secs(2),
    )
    .expect("wrong-database pool constructor");
    let wrong_database = waddle_server::test_support::database_from_attested_postgres_pool(
        "wrong-database-identity",
        wrong_database_pool,
    );
    assert!(
        waddle_server::test_support::attested_raw_ingress_candidate_write(
            &wrong_database,
            &wrong_database,
            uuid::Uuid::new_v4(),
        )
        .await
        .is_err(),
        "wrong current database fails before application DML"
    );
    drop(wrong_database);
    assert_eq!(
        ingress_message_count(
            &wrong_database_fixture.admin,
            &wrong_database_fixture.target
        )
        .await,
        wrong_database_count,
        "wrong-database identity mismatch precedes application DML"
    );
    wrong_database_fixture.cleanup().await;

    sqlx::query(&format!(
        "UPDATE \"{}\"._lineage SET format = 2 WHERE id = 1",
        fixture.target
    ))
    .execute(&writer_admin)
    .await
    .expect("poison lineage format");
    assert!(
        waddle_server::test_support::attested_raw_ingress_candidate_write(
            &database,
            &database,
            uuid::Uuid::new_v4(),
        )
        .await
        .is_err(),
        "unsupported lineage format fails before application DML"
    );
    sqlx::query(&format!(
        "UPDATE \"{}\"._lineage SET format = 1 WHERE id = 1",
        fixture.target
    ))
    .execute(&writer_admin)
    .await
    .expect("restore supported lineage format");

    let wrong_deployment = LineageConfig {
        deployment_uuid: Some(DeploymentUuid(uuid::Uuid::new_v4())),
        action: None,
    };
    assert!(
        waddle_server::test_support::attested_uow_candidate_write(
            &database,
            wrong_deployment,
            uuid::Uuid::new_v4(),
        )
        .await
        .is_err(),
        "attested UoW refuses a caller deployment mismatch before DML"
    );
    assert_eq!(
        ingress_message_count(&writer_admin, &fixture.target).await,
        count_before,
        "deployment mismatch does not reach application DML"
    );

    sqlx::query(&format!(
        "GRANT {} TO {}",
        fixture.outsider, fixture.runtime
    ))
    .execute(&fixture.cluster_admin)
    .await
    .expect("allow deliberate SET ROLE poisoning");
    let role_pool = attested_pool(
        fixture.runtime_options.clone(),
        config.clone(),
        1,
        Duration::from_secs(2),
    )
    .expect("role-poisoning pool");
    let mut role_connection = role_pool.acquire_for_test().await.expect("runtime session");
    sqlx::query(&format!("SET ROLE {}", fixture.outsider))
        .execute(&mut *role_connection)
        .await
        .expect("poison effective role");
    assert!(
        attest_connection(&mut role_connection, &config)
            .await
            .is_err(),
        "physical attestor refuses the role-poisoned connection"
    );
    role_connection.return_to_pool().await;
    let role_database = waddle_server::test_support::database_from_attested_postgres_pool(
        "wrong-effective-role",
        role_pool,
    );
    waddle_server::test_support::attested_raw_ingress_candidate_write(
        &role_database,
        &role_database,
        uuid::Uuid::new_v4(),
    )
    .await
    .expect("pool discards the role-poisoned session before its verified replacement writes");
    sqlx::query(&format!(
        "REVOKE {} FROM {}",
        fixture.outsider, fixture.runtime
    ))
    .execute(&fixture.cluster_admin)
    .await
    .expect("remove deliberate SET ROLE membership");

    sqlx::query(&format!(
        "DROP FUNCTION {}.read_physical_identity()",
        fixture.trusted
    ))
    .execute(&writer_admin)
    .await
    .expect("remove physical attestor function");
    assert!(
        waddle_server::test_support::attested_raw_ingress_candidate_write(
            &database,
            &database,
            uuid::Uuid::new_v4(),
        )
        .await
        .is_err(),
        "missing trusted function fails before application DML"
    );

    assert_eq!(
        ingress_message_count(&writer_admin, &fixture.target).await,
        count_before + 1,
        "only the writer on the replacement session that passed attestation reaches application DML"
    );
    assert!(matches!(
        attested_pool(
            fixture.admin_options.clone(),
            config,
            1,
            Duration::from_secs(2)
        ),
        Err(PhysicalAttestationError::WrongConfiguredLogin)
    ));

    drop(database);
    drop(ordinary_database);
    drop(wrong_schema_database);
    drop(hostile_database);
    drop(role_database);
    writer_admin.close().await;
    fixture.cleanup().await;
}

#[cfg(feature = "test-support")]
#[tokio::test]
async fn attested_shared_pool_keeps_main_and_ingress_admission_disjoint() {
    let _serial = CATALOG_GRANT_LOCK.lock().await;
    let Some(url) = test_url() else { return };
    let fixture = Fixture::new(url).await;
    let (_boundary_url, config) = prepare_attested_writer_fixture(&fixture).await;
    let pool = attested_pool(
        fixture.runtime_options.clone(),
        config,
        3,
        Duration::from_millis(200),
    )
    .expect("attested shared runtime pool");
    let database_pool = waddle_server::test_support::database_pool_from_attested_postgres_pool(
        "attested-shared-admission",
        pool,
        2,
        1,
    )
    .await
    .expect("exact main and ingress lane budgets");
    let ingress = database_pool.ingress();
    assert!(!database_pool.global().has_control_plane_pool());
    assert!(
        database_pool.global().control_plane_guard().await.is_err(),
        "attested constructor must not open an un-attested control pool"
    );
    let lineage = LineageConfig {
        deployment_uuid: Some(fixture.lineage.deployment_uuid),
        action: None,
    };

    let main_tx_one = database_pool
        .global()
        .begin()
        .await
        .expect("first main lane transaction");
    let main_tx_two = database_pool
        .global()
        .begin()
        .await
        .expect("second main lane transaction");
    let global_uow = waddle_server::ingress_uow::IngressUnitOfWork::open(
        database_pool.global().clone(),
        lineage.clone(),
    )
    .expect("direct UoW keeps the supplied main admission lane");
    assert!(
        global_uow
            .begin_with_timeouts(Duration::from_millis(200), Duration::from_millis(500))
            .await
            .is_err(),
        "a direct UoW cannot borrow the reserved ingress lane from a main handle"
    );
    let unit_of_work =
        waddle_server::ingress_uow::IngressUnitOfWork::open(ingress.clone(), lineage.clone())
            .expect("open ingress UoW over the attested ingress lane");
    let ingress_tx = unit_of_work
        .begin_with_timeouts(Duration::from_millis(200), Duration::from_millis(500))
        .await
        .expect("ingress remains admissible while main lane is full");
    ingress_tx
        .commit()
        .await
        .expect("release the ingress lane while main remains saturated");

    let startup_authority = waddle_server::test_support::create_ingress_authority_at_startup(
        &waddle_server::config::IngressConfig {
            pool_size: 1,
            retry_attempts: 1,
        },
        &database_pool,
        &lineage,
    )
    .await
    .expect("startup uses the reserved ingress lane while the main lane is full");
    assert!(
        startup_authority
            .drain_and_join(Duration::from_secs(1))
            .await
    );
    drop(startup_authority);

    let legacy_authority = waddle_server::ingress::IngressAuthority::try_new(
        waddle_server::config::IngressConfig {
            pool_size: 1,
            retry_attempts: 1,
        },
        database_pool.global().clone(),
        lineage.clone(),
        #[cfg(feature = "clustering")]
        None,
    )
    .await;
    assert!(matches!(
        legacy_authority,
        Err(waddle_server::ingress::IngressStartupError::AttestedIngressPoolRequired)
    ));

    let actor_result = database_pool
        .global_actor()
        .ask(waddle_server::db::actor::DbQuery {
            sql: "SELECT 1".to_owned(),
            params: Vec::new(),
        })
        .await;
    assert!(
        actor_result.is_err(),
        "DbActor must use the main admission lane"
    );
    let wrong_lane_authority =
        waddle_server::ingress::IngressAuthority::try_new_with_attested_database(
            waddle_server::config::IngressConfig {
                pool_size: 1,
                retry_attempts: 1,
            },
            database_pool.global().clone(),
            LineageConfig {
                deployment_uuid: Some(fixture.lineage.deployment_uuid),
                action: None,
            },
            #[cfg(feature = "clustering")]
            None,
        )
        .await;
    assert!(matches!(
        wrong_lane_authority,
        Err(waddle_server::ingress::IngressStartupError::AttestedIngressPoolRequired)
    ));
    assert!(
        !waddle_server::test_support::detached_startup_connection_is_available(&ingress).await,
        "startup-only detached checkout is closed after reserved lanes exist"
    );

    drop(main_tx_one);
    let marker = format!("admission_{}", uuid::Uuid::new_v4().simple());
    let guard = database_pool.global().guard().await.expect("main guard");
    let slow_guard = guard.clone();
    let query = format!("SELECT pg_sleep(1) /* {marker} */");
    let slow_query = tokio::spawn(async move { slow_guard.query(&query, ()).await });
    wait_for_active_query(&fixture.admin, &marker).await;

    assert!(
        guard.query("SELECT 1", ()).await.is_err(),
        "a cloned guard must wait for and obey the same main lane cap"
    );
    let actor_result = database_pool
        .global_actor()
        .ask(waddle_server::db::actor::DbQuery {
            sql: "SELECT 1".to_owned(),
            params: Vec::new(),
        })
        .await;
    assert!(
        actor_result.is_err(),
        "DbActor cannot bypass the main lane cap"
    );

    drop(main_tx_two);
    slow_query
        .await
        .expect("join slow guard query")
        .expect("slow guard query finishes");
    let authority = waddle_server::ingress::IngressAuthority::try_new_with_attested_database(
        waddle_server::config::IngressConfig {
            pool_size: 1,
            retry_attempts: 1,
        },
        ingress.clone(),
        LineageConfig {
            deployment_uuid: Some(fixture.lineage.deployment_uuid),
            action: None,
        },
        #[cfg(feature = "clustering")]
        None,
    )
    .await
    .expect("authority accepts only the attested ingress lane");
    assert!(authority.drain_and_join(Duration::from_secs(1)).await);
    drop(unit_of_work);
    drop(database_pool);
    fixture.cleanup().await;
}

#[cfg(feature = "test-support")]
#[tokio::test]
async fn attested_database_actor_creates_and_reads_auth_session_on_one_attested_backend() {
    let _serial = CATALOG_GRANT_LOCK.lock().await;
    let Some(url) = test_url() else { return };
    let fixture = Fixture::new(url).await;
    let (_boundary_url, config) = prepare_attested_writer_fixture(&fixture).await;
    let pool = attested_pool(
        fixture.runtime_options.clone(),
        config,
        1,
        Duration::from_secs(2),
    )
    .expect("attested runtime pool");
    let mut shadow_session = pool
        .acquire_for_test()
        .await
        .expect("first attested runtime session");
    let setup_pid: i32 = sqlx::query_scalar("SELECT pg_catalog.pg_backend_pid()")
        .fetch_one(&mut *shadow_session)
        .await
        .expect("shadow-session backend PID");
    let fresh_path: String = sqlx::query_scalar(
        "SELECT pg_catalog.array_to_string(pg_catalog.current_schemas(false), ',')",
    )
    .fetch_one(&mut *shadow_session)
    .await
    .expect("fresh after_connect search path");
    let fresh_schemas: Vec<&str> = fresh_path.split(',').collect();
    assert_eq!(fresh_schemas.first(), Some(&fixture.target.as_str()));
    assert!(fresh_schemas.len() <= 2);
    assert!(fresh_schemas
        .get(1)
        .is_none_or(|schema| schema.starts_with("pg_temp_")));

    set_runtime_temp_privilege(&fixture, true).await;
    sqlx::query(
        "CREATE TEMP TABLE users \
         (jid TEXT, username TEXT, xmpp_localpart TEXT, localpart_key TEXT, \
          created_at TEXT, updated_at TEXT)",
    )
    .execute(&mut *shadow_session)
    .await
    .expect("create persistent temporary users shadow");
    sqlx::query(
        "CREATE TEMP TABLE sessions \
         (id TEXT, user_jid TEXT, token_hash TEXT, auth_context_id TEXT, \
          auth_context_version BIGINT, principal_auth_epoch BIGINT, expires_at TEXT, \
          created_at TEXT, last_used_at TEXT)",
    )
    .execute(&mut *shadow_session)
    .await
    .expect("create persistent temporary sessions shadow");
    sqlx::query(
        "INSERT INTO pg_temp.sessions (id, expires_at) \
         VALUES ('temp-shadow-session', '2030-01-01T00:00:00Z')",
    )
    .execute(&mut *shadow_session)
    .await
    .expect("seed a principal-shaped temporary session row");
    sqlx::query(&format!("SET search_path TO \"{}\"", fixture.target))
        .execute(&mut *shadow_session)
        .await
        .expect("restore schema-only path to expose implicit TEMP lookup");
    for relation in ["users", "sessions"] {
        let shadow_schema: String = sqlx::query_scalar(&format!(
            "SELECT n.nspname FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE c.oid = pg_catalog.to_regclass('{relation}')"
        ))
        .fetch_one(&mut *shadow_session)
        .await
        .expect("resolve pre-checkout TEMP shadow");
        assert!(shadow_schema.starts_with("pg_temp_"));
    }
    set_runtime_temp_privilege(&fixture, false).await;
    shadow_session.return_to_pool().await;

    let shadow_saved_sessions = format!("sessions_shadow_saved_{}", uuid::Uuid::new_v4().simple());
    sqlx::query(&format!(
        "ALTER TABLE \"{}\".sessions RENAME TO {shadow_saved_sessions}",
        fixture.target
    ))
    .execute(&fixture.admin)
    .await
    .expect("remove durable sessions while retaining seeded TEMP twin");

    let database = waddle_server::test_support::database_from_attested_postgres_pool(
        "attested-auth-session",
        pool,
    );
    assert_eq!(
        database.database_url(),
        "postgres://[attested-pool?mode=memory",
        "the non-round-trippable PgConnectOptions must not become a child-pool DSN"
    );
    let attested_pool_url = database.database_url();
    assert!(
        PgConnectOptions::from_str(attested_pool_url).is_err(),
        "the attested-pool marker must be rejected by SQLx's PostgreSQL URL parser"
    );
    let sqlite_fallback_path = sqlx::sqlite::SqliteConnectOptions::from_str(attested_pool_url)
        .expect("SQLite fallback marker parses without disk mode")
        .get_filename()
        .to_owned();
    assert!(
        !sqlite_fallback_path.exists(),
        "the safe SQLite marker path must not already exist"
    );
    assert!(
        waddle_server::sm_persistence::DatabaseSmPersistence::open(Some(attested_pool_url))
            .await
            .is_err(),
        "the public SM opener must reject the non-reconnectable pool marker"
    );
    assert!(
        waddle_server::pending_delivery::DatabasePendingDeliveryStorage::open(
            Some(attested_pool_url),
            waddle_xmpp::pending_delivery::QuotaPolicy::default_policy(),
        )
        .await
        .is_err(),
        "the public pending-delivery opener must reject the non-reconnectable pool marker"
    );
    assert!(
        !sqlite_fallback_path.exists(),
        "public child-store openers must not create a SQLite file from the marker"
    );
    let writer_admin = PgPool::connect_with(fixture.admin_options.clone())
        .await
        .expect("schema-qualified actor observer");
    let normalized_guard = database.guard().await.expect("normalized attested guard");
    let mut normalized_rows = normalized_guard
        .query(
            "SELECT pg_catalog.pg_backend_pid(), pg_catalog.current_schema()::text, \
             pg_catalog.array_to_string( \
                 pg_catalog.current_schemas(false), ','\
             ), pg_catalog.to_regclass('pg_temp.users') IS NULL, \
             pg_catalog.to_regclass('pg_temp.sessions') IS NULL",
            (),
        )
        .await
        .expect("inspect normalized reused actor session");
    let normalized_row = normalized_rows
        .next()
        .await
        .expect("read normalized session")
        .expect("normalized session row");
    let normalized_pid: i32 = normalized_row.get(0).expect("normalized backend PID");
    let normalized_schema: String = normalized_row.get(1).expect("normalized schema");
    let normalized_path: String = normalized_row.get(2).expect("normalized path");
    let normalized_schemas: Vec<&str> = normalized_path.split(',').collect();
    let temp_users_cleared: bool = normalized_row.get(3).expect("TEMP users cleanup");
    let temp_sessions_cleared: bool = normalized_row.get(4).expect("TEMP sessions cleanup");
    assert_eq!(
        normalized_pid, setup_pid,
        "reused the original backend after clearing its TEMP relations"
    );
    assert_eq!(normalized_schema, fixture.target);
    assert_eq!(normalized_schemas.first(), Some(&fixture.target.as_str()));
    assert!(normalized_schemas.len() <= 2);
    assert!(normalized_schemas
        .get(1)
        .is_none_or(|schema| schema.starts_with("pg_temp_")));
    assert!(temp_users_cleared);
    assert!(temp_sessions_cleared);
    drop(normalized_rows);
    drop(normalized_guard);

    let actor: kameo::actor::ActorRef<waddle_server::db::actor::DbActor> =
        kameo::actor::Spawn::spawn(waddle_server::db::actor::DbActor::new(database.clone()));
    assert!(
        actor
            .ask(waddle_server::db::actor::DbQueryOne {
                sql: "SELECT expires_at FROM sessions WHERE id = ?".to_owned(),
                params: waddle_server::db_params!["temp-shadow-session"],
            })
            .await
            .is_err(),
        "a principal-style unqualified read cannot assert from the retained TEMP row"
    );
    sqlx::query(&format!(
        "ALTER TABLE \"{}\".{shadow_saved_sessions} RENAME TO sessions",
        fixture.target
    ))
    .execute(&writer_admin)
    .await
    .expect("restore durable sessions after the TEMP cleanup assertion");

    let session_id = uuid::Uuid::new_v4().to_string();
    let user_jid = format!("{}@auth.attested.test", uuid::Uuid::new_v4().simple());
    let username = format!("attested_{}", uuid::Uuid::new_v4().simple());
    let xmpp_localpart = username.clone();
    let localpart_key: jid::NodePart = jid::NodePart::new(&xmpp_localpart)
        .expect("valid localpart")
        .into();
    let localpart_key_text = localpart_key.as_str().to_owned();
    let token_hash = format!("token_{}", uuid::Uuid::new_v4().simple());
    let auth_context_id = uuid::Uuid::new_v4();
    let created_at = "2026-11-01T00:00:00Z".to_owned();

    actor
        .ask(waddle_server::db::actor::CreateAuthSession {
            session_id: session_id.clone(),
            user_jid: user_jid.clone(),
            username: username.clone(),
            xmpp_localpart,
            localpart_key: Some(localpart_key),
            tenant_id: "auth.attested.test".to_owned(),
            token_hash: token_hash.clone(),
            auth_context_id,
            auth_context_version: 7,
            principal_auth_epoch: 3,
            expires_at: None,
            created_at: created_at.clone(),
            last_used_at: created_at,
        })
        .await
        .expect("Database::begin writes through attested main lane");

    let row: Vec<waddle_server::db::Value> = actor
        .ask(waddle_server::db::actor::DbQueryOne {
            sql: format!(
                "SELECT users.username, users.localpart_key, sessions.token_hash, \
                 sessions.auth_context_id, sessions.auth_context_version, \
                 sessions.principal_auth_epoch \
                 FROM \"{}\".users AS users \
                 JOIN \"{}\".sessions AS sessions ON sessions.user_jid = users.jid \
                 WHERE sessions.id = ?",
                fixture.target, fixture.target
            ),
            params: waddle_server::db_params![&session_id],
        })
        .await
        .expect("actor accepts auth-session read")
        .expect("created session row");

    assert_eq!(row[0], waddle_server::db::Value::Text(username.clone()));
    assert_eq!(row[1], waddle_server::db::Value::Text(localpart_key_text));
    assert_eq!(row[2], waddle_server::db::Value::Text(token_hash));
    assert_eq!(
        row[3],
        waddle_server::db::Value::Text(auth_context_id.to_string())
    );
    assert_eq!(row[4], waddle_server::db::Value::Integer(7));
    assert_eq!(row[5], waddle_server::db::Value::Integer(3));

    let durable_rows: (i64, i64) = sqlx::query_as(&format!(
        "SELECT \
             (SELECT count(*) FROM \"{}\".users WHERE jid = $1), \
             (SELECT count(*) FROM \"{}\".sessions WHERE id = $2)",
        fixture.target, fixture.target
    ))
    .bind(&user_jid)
    .bind(&session_id)
    .fetch_one(&writer_admin)
    .await
    .expect("schema-qualified durable auth-session readback");
    assert_eq!(durable_rows, (1, 1));

    let saved_users = format!("users_saved_{}", uuid::Uuid::new_v4().simple());
    sqlx::query(&format!(
        "ALTER TABLE \"{}\".users RENAME TO {saved_users}",
        fixture.target
    ))
    .execute(&writer_admin)
    .await
    .expect("remove durable users name while keeping TEMP twin");
    let missing_users_id = uuid::Uuid::new_v4().to_string();
    let missing_users_jid = format!("{}@auth.attested.test", uuid::Uuid::new_v4().simple());
    let missing_users_username = format!("attested_{}", uuid::Uuid::new_v4().simple());
    let missing_users_localpart = missing_users_username.clone();
    let missing_users_key: jid::NodePart = jid::NodePart::new(&missing_users_localpart)
        .expect("valid missing-users localpart")
        .into();
    assert!(
        actor
            .ask(waddle_server::db::actor::CreateAuthSession {
                session_id: missing_users_id.clone(),
                user_jid: missing_users_jid.clone(),
                username: missing_users_username,
                xmpp_localpart: missing_users_localpart,
                localpart_key: Some(missing_users_key),
                tenant_id: "auth.attested.test".to_owned(),
                token_hash: "missing-users-token".to_owned(),
                auth_context_id: uuid::Uuid::new_v4(),
                auth_context_version: 7,
                principal_auth_epoch: 3,
                expires_at: None,
                created_at: "2026-11-02T00:00:00Z".to_owned(),
                last_used_at: "2026-11-02T00:00:00Z".to_owned(),
            })
            .await
            .is_err(),
        "qualified users INSERT fails when the durable target relation is absent"
    );
    let temp_users_row = actor
        .ask(waddle_server::db::actor::DbQueryOne {
            sql: "SELECT pg_catalog.to_regclass('pg_temp.users') IS NULL".to_owned(),
            params: Vec::new(),
        })
        .await
        .expect("inspect users shadow on the same backend")
        .expect("users shadow count");
    assert_eq!(temp_users_row[0], waddle_server::db::Value::Integer(1));
    sqlx::query(&format!(
        "ALTER TABLE \"{}\".{saved_users} RENAME TO users",
        fixture.target
    ))
    .execute(&writer_admin)
    .await
    .expect("restore durable users relation");

    let saved_sessions = format!("sessions_saved_{}", uuid::Uuid::new_v4().simple());
    sqlx::query(&format!(
        "ALTER TABLE \"{}\".sessions RENAME TO {saved_sessions}",
        fixture.target
    ))
    .execute(&writer_admin)
    .await
    .expect("remove durable sessions name while keeping TEMP twin");
    let missing_sessions_id = uuid::Uuid::new_v4().to_string();
    let missing_sessions_jid = format!("{}@auth.attested.test", uuid::Uuid::new_v4().simple());
    let missing_sessions_username = format!("attested_{}", uuid::Uuid::new_v4().simple());
    let missing_sessions_localpart = missing_sessions_username.clone();
    let missing_sessions_key: jid::NodePart = jid::NodePart::new(&missing_sessions_localpart)
        .expect("valid missing-sessions localpart")
        .into();
    assert!(
        actor
            .ask(waddle_server::db::actor::CreateAuthSession {
                session_id: missing_sessions_id.clone(),
                user_jid: missing_sessions_jid,
                username: missing_sessions_username,
                xmpp_localpart: missing_sessions_localpart,
                localpart_key: Some(missing_sessions_key),
                tenant_id: "auth.attested.test".to_owned(),
                token_hash: "missing-sessions-token".to_owned(),
                auth_context_id: uuid::Uuid::new_v4(),
                auth_context_version: 7,
                principal_auth_epoch: 3,
                expires_at: None,
                created_at: "2026-11-02T00:00:00Z".to_owned(),
                last_used_at: "2026-11-02T00:00:00Z".to_owned(),
            })
            .await
            .is_err(),
        "qualified sessions INSERT fails when the durable target relation is absent"
    );
    let temp_sessions_row = actor
        .ask(waddle_server::db::actor::DbQueryOne {
            sql: "SELECT pg_catalog.to_regclass('pg_temp.sessions') IS NULL".to_owned(),
            params: Vec::new(),
        })
        .await
        .expect("inspect sessions shadow on the same backend")
        .expect("sessions shadow count");
    assert_eq!(temp_sessions_row[0], waddle_server::db::Value::Integer(1));
    sqlx::query(&format!(
        "ALTER TABLE \"{}\".{saved_sessions} RENAME TO sessions",
        fixture.target
    ))
    .execute(&writer_admin)
    .await
    .expect("restore durable sessions relation");

    actor.kill();
    actor.wait_for_shutdown().await;
    drop(database);
    writer_admin.close().await;
    fixture.cleanup().await;
}

#[cfg(feature = "test-support")]
#[tokio::test]
async fn attested_pool_rejects_temp_privilege_drift_on_fresh_and_reused_sessions() {
    let _serial = CATALOG_GRANT_LOCK.lock().await;
    let Some(url) = test_url() else { return };
    let fixture = Fixture::new(url).await;
    let (_boundary_url, config) = prepare_attested_writer_fixture(&fixture).await;

    set_runtime_temp_privilege(&fixture, true).await;
    let fresh_pool = attested_pool(
        fixture.runtime_options.clone(),
        config.clone(),
        1,
        Duration::from_millis(250),
    )
    .expect("fresh TEMP-drift pool");
    assert!(
        fresh_pool.acquire_for_test().await.is_err(),
        "after_connect refuses a runtime login with effective TEMP privilege"
    );
    fresh_pool.close().await;
    set_runtime_temp_privilege(&fixture, false).await;

    let warm_pool = attested_pool(
        fixture.runtime_options.clone(),
        config,
        1,
        Duration::from_millis(250),
    )
    .expect("warm TEMP-drift pool");
    let mut warm_session = warm_pool
        .acquire_for_test()
        .await
        .expect("initial session without TEMP privilege");
    let original_pid: i32 = sqlx::query_scalar("SELECT pg_catalog.pg_backend_pid()")
        .fetch_one(&mut *warm_session)
        .await
        .expect("initial backend PID");
    warm_session.return_to_pool().await;

    set_runtime_temp_privilege(&fixture, true).await;
    assert!(
        warm_pool.acquire_for_test().await.is_err(),
        "before_acquire refuses a warmed idle session after effective TEMP grant drift"
    );
    set_runtime_temp_privilege(&fixture, false).await;
    let mut recovered_session = warm_pool
        .acquire_for_test()
        .await
        .expect("pool recovers after TEMP privilege is revoked");
    let recovered_pid: i32 = sqlx::query_scalar("SELECT pg_catalog.pg_backend_pid()")
        .fetch_one(&mut *recovered_session)
        .await
        .expect("recovered backend PID");
    assert_ne!(
        recovered_pid, original_pid,
        "the session refused at checkout is discarded rather than returned unchecked"
    );
    recovered_session.return_to_pool().await;
    warm_pool.close().await;
    fixture.cleanup().await;
}

#[cfg(feature = "test-support")]
#[tokio::test]
async fn actual_v1009_restricted_role_uow_receipt_and_descendant_compatibility() {
    let _serial = CATALOG_GRANT_LOCK.lock().await;
    let Some(url) = test_url() else { return };
    let fixture = Fixture::new(url).await;
    let config = prepare_v1009_application_fixture(&fixture).await;
    run_restricted_role_application_compatibility(fixture, config, "v1009").await;
}

#[cfg(feature = "test-support")]
#[tokio::test]
async fn candidate_guard_restricted_role_uow_receipt_and_descendant_compatibility() {
    let _serial = CATALOG_GRANT_LOCK.lock().await;
    let Some(url) = test_url() else { return };
    let fixture = Fixture::new(url).await;
    let config = prepare_candidate_application_fixture(&fixture).await;
    run_restricted_role_application_compatibility(fixture, config, "candidate").await;
}

#[cfg(feature = "test-support")]
async fn run_restricted_role_application_compatibility(
    fixture: Fixture,
    config: PhysicalAttestationConfig,
    application_label: &str,
) {
    let writer_application = format!(
        "{application_label}_writer_{}",
        uuid::Uuid::new_v4().simple()
    );
    let runtime_options = fixture
        .runtime_options
        .clone()
        .application_name(&writer_application);
    let attested = attested_pool(runtime_options, config, 2, Duration::from_secs(3))
        .expect("two physical slots for the shared main and ingress lanes");
    let database_pool = waddle_server::test_support::database_pool_from_attested_postgres_pool(
        "restricted-role-compat",
        attested,
        1,
        1,
    )
    .await
    .expect("assemble attested shared DatabasePool");
    let ingress_database = database_pool.ingress();
    let lineage = LineageConfig {
        deployment_uuid: Some(fixture.lineage.deployment_uuid),
        action: None,
    };
    let uow = waddle_server::ingress_uow::IngressUnitOfWork::open(
        ingress_database.clone(),
        lineage.clone(),
    )
    .expect("open attested ingress UoW");

    // The UoW reads the epoch singleton FOR SHARE before any application
    // write. Prove the SELECT-only role fails at that real boundary.
    let mut runtime = PgConnection::connect_with(&fixture.runtime_options)
        .await
        .expect("restricted runtime login");
    let share_error = sqlx::query(&format!(
        "SELECT epoch FROM \"{}\".ingress_protocol_epoch WHERE id = 1 FOR SHARE",
        fixture.target
    ))
    .fetch_one(&mut runtime)
    .await
    .expect_err("SELECT-only role cannot take the epoch row lock");
    assert!(matches!(
        &share_error,
        sqlx::Error::Database(error) if error.code().as_deref() == Some("42501")
    ));
    let select_only = uow.begin().await;
    assert!(
        select_only.is_err(),
        "actual attested UoW must fail with SELECT-only epoch access"
    );
    drop(select_only);

    let messages_before: i64 = sqlx::query_scalar(&format!(
        "SELECT count(*) FROM \"{}\".ingress_messages",
        fixture.target
    ))
    .fetch_one(&fixture.admin)
    .await
    .expect("read pre-write message count");
    assert_eq!(
        messages_before, 0,
        "failed begin performs no application DML"
    );

    sqlx::query(&format!(
        "GRANT UPDATE (id) ON {}.ingress_protocol_epoch TO {}",
        fixture.target, fixture.runtime
    ))
    .execute(&fixture.admin)
    .await
    .expect("grant only UPDATE(id) needed by SELECT FOR SHARE");
    let relation = format!("\"{}\".ingress_protocol_epoch", fixture.target);
    let (can_update_id, can_update_epoch): (bool, bool) = sqlx::query_as(
        "SELECT pg_catalog.has_column_privilege(current_user, $1, 'id', 'UPDATE'), \
                pg_catalog.has_column_privilege(current_user, $1, 'epoch', 'UPDATE')",
    )
    .bind(&relation)
    .fetch_one(&mut runtime)
    .await
    .expect("inspect exact epoch-column grants");
    assert!(can_update_id, "runtime has only the id-column UPDATE grant");
    assert!(!can_update_epoch, "runtime cannot update the epoch column");
    sqlx::query(&format!(
        "UPDATE \"{}\".ingress_protocol_epoch SET id = id WHERE false",
        fixture.target
    ))
    .execute(&mut runtime)
    .await
    .expect("id-only UPDATE privilege is usable without changing the row");
    let epoch_update_error = sqlx::query(&format!(
        "UPDATE \"{}\".ingress_protocol_epoch SET epoch = epoch WHERE false",
        fixture.target
    ))
    .execute(&mut runtime)
    .await
    .expect_err("runtime cannot update the epoch column");
    assert!(matches!(
        &epoch_update_error,
        sqlx::Error::Database(error) if error.code().as_deref() == Some("42501")
    ));
    assert_epoch_id_update_refused(&fixture, &mut runtime, application_label, 0).await;

    let create_error = sqlx::query(&format!(
        "CREATE TABLE \"{}\".runtime_forbidden (id INTEGER)",
        fixture.target
    ))
    .execute(&mut runtime)
    .await
    .expect_err("runtime cannot CREATE in the target schema");
    assert!(matches!(
        &create_error,
        sqlx::Error::Database(error) if error.code().as_deref() == Some("42501")
    ));
    let temp_error = sqlx::query("CREATE TEMP TABLE runtime_forbidden_temp (id INTEGER)")
        .execute(&mut runtime)
        .await
        .expect_err("runtime cannot create TEMP objects");
    assert!(matches!(
        &temp_error,
        sqlx::Error::Database(error) if error.code().as_deref() == Some("42501")
    ));
    let truncate_error = sqlx::query(&format!("TRUNCATE \"{}\".ingress_messages", fixture.target))
        .execute(&mut runtime)
        .await
        .expect_err("runtime cannot TRUNCATE protected data");
    assert!(matches!(
        &truncate_error,
        sqlx::Error::Database(error) if error.code().as_deref() == Some("42501")
    ));
    for role in [&fixture.definer, &fixture.installer] {
        assert!(
            sqlx::query(&format!("SET ROLE {role}"))
                .execute(&mut runtime)
                .await
                .is_err(),
            "runtime cannot SET ROLE {role}"
        );
    }
    let disable_trigger_error = sqlx::query(&format!(
        "ALTER TABLE \"{}\".ingress_messages DISABLE TRIGGER ALL",
        fixture.target
    ))
    .execute(&mut runtime)
    .await
    .expect_err("runtime cannot disable protected-table triggers");
    assert!(matches!(
        &disable_trigger_error,
        sqlx::Error::Database(error) if error.code().as_deref() == Some("42501")
    ));
    drop(runtime);

    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let first_key = MessageKey::new();
    let first_intent = restricted_role_route_intent();
    let first_database = ingress_database.clone();
    let first_lineage = lineage.clone();
    let first_write = tokio::spawn(async move {
        waddle_server::test_support::attested_uow_receipt_and_descendant_write(
            &first_database,
            first_lineage,
            first_key,
            waddle_xmpp::ingress::SemanticDigest::from_storage(1, [11_u8; 32])
                .expect("first canonical digest"),
            first_intent,
            uuid::Uuid::new_v4(),
            Some((ready_tx, release_rx)),
        )
        .await
    });
    let writer_pid = tokio::time::timeout(Duration::from_secs(5), ready_rx)
        .await
        .expect("first UoW reaches the application-write barrier")
        .expect("first UoW has written and holds its epoch lock");

    // An AX-first owner transition queues behind the real UoW's ACCESS SHARE
    // relation lock on the epoch table. Release the writer only after
    // PostgreSQL reports that exact wait.
    let transition_application = format!("v1009_transition_{}", uuid::Uuid::new_v4().simple());
    let transition_options = fixture
        .admin_options
        .clone()
        .application_name(&transition_application);
    let transition_target = fixture.target.clone();
    let lineage_uuid = fixture.lineage.lineage_uuid.0;
    let transition = tokio::spawn(async move {
        let mut connection = PgConnection::connect_with(&transition_options).await?;
        sqlx::query("BEGIN ISOLATION LEVEL READ COMMITTED")
            .execute(&mut connection)
            .await?;
        sqlx::query(&format!(
            "LOCK TABLE ONLY \"{}\".ingress_protocol_epoch IN ACCESS EXCLUSIVE MODE",
            transition_target
        ))
        .execute(&mut connection)
        .await?;
        sqlx::query(&format!(
            "UPDATE \"{}\".ingress_protocol_epoch \
             SET epoch = 1, activated_at = now(), lineage_uuid = $1 WHERE id = 1",
            transition_target
        ))
        .bind(lineage_uuid)
        .execute(&mut connection)
        .await?;
        sqlx::query("COMMIT").execute(&mut connection).await?;
        Ok::<(), sqlx::Error>(())
    });
    wait_for_blocked_application(&fixture.admin, &transition_application, writer_pid).await;
    release_tx.send(()).expect("release epoch-zero UoW");
    let first_epoch = tokio::time::timeout(Duration::from_secs(5), first_write)
        .await
        .expect("epoch-zero UoW completes after the barrier is released")
        .expect("epoch-zero writer task")
        .expect("UoW commit");
    assert_eq!(first_epoch, ProtocolEpoch::ZERO);
    tokio::time::timeout(Duration::from_secs(5), transition)
        .await
        .expect("owner transition completes after the writer releases its lock")
        .expect("owner transition task")
        .expect("AX-first epoch transition");

    let second_key = MessageKey::new();
    let second_database = ingress_database.clone();
    let epoch_one = waddle_server::test_support::attested_uow_receipt_and_descendant_write(
        &second_database,
        lineage,
        second_key,
        waddle_xmpp::ingress::SemanticDigest::from_storage(1, [12_u8; 32])
            .expect("second canonical digest"),
        restricted_role_route_intent(),
        uuid::Uuid::new_v4(),
        None,
    )
    .await
    .expect("actual UoW receipt and descendant write at epoch one");
    assert_eq!(epoch_one, ProtocolEpoch::from_storage(1));

    let mut runtime_epoch_one = PgConnection::connect_with(&fixture.runtime_options)
        .await
        .expect("restricted runtime login after transition");
    assert_epoch_id_update_refused(&fixture, &mut runtime_epoch_one, application_label, 1).await;
    drop(runtime_epoch_one);

    let epoch: i64 = sqlx::query_scalar(&format!(
        "SELECT epoch FROM \"{}\".ingress_protocol_epoch WHERE id = 1",
        fixture.target
    ))
    .fetch_one(&fixture.admin)
    .await
    .expect("read final live epoch");
    assert_eq!(epoch, 1);
    for table in [
        "ingress_messages",
        "ingress_effect_intents",
        "ingress_effect_receipts",
        "ingress_deliveries",
        "ingress_effect_descendants",
    ] {
        let count: i64 = sqlx::query_scalar(&format!(
            "SELECT count(*) FROM \"{}\".{table}",
            fixture.target
        ))
        .fetch_one(&fixture.admin)
        .await
        .expect("schema-qualified application write count");
        assert_eq!(count, 2, "each supported UoW wrote {table}");
    }

    drop(uow);
    drop(ingress_database);
    drop(database_pool);
    fixture.cleanup().await;
}

#[cfg(feature = "test-support")]
async fn assert_epoch_id_update_refused(
    fixture: &Fixture,
    runtime: &mut PgConnection,
    application_label: &str,
    expected_epoch: i64,
) {
    let error = sqlx::query(&format!(
        "UPDATE \"{}\".ingress_protocol_epoch SET id = id WHERE id = 1",
        fixture.target
    ))
    .execute(runtime)
    .await
    .expect_err("the epoch row trigger refuses an id-only update");
    assert!(matches!(
        &error,
        sqlx::Error::Database(database_error) if database_error.code().as_deref() == Some("P0001")
    ));
    let message = error.to_string();
    if application_label == "candidate" {
        assert!(message.contains("ACCESS EXCLUSIVE first"), "{message}");
    } else {
        assert!(
            message.contains("must advance exactly one step"),
            "{message}"
        );
    }

    let row: (i32, i64) = sqlx::query_as(&format!(
        "SELECT id, epoch FROM \"{}\".ingress_protocol_epoch WHERE id = 1",
        fixture.target
    ))
    .fetch_one(&fixture.admin)
    .await
    .expect("read epoch singleton after rejected id update");
    assert_eq!(row, (1, expected_epoch));
}

#[cfg(feature = "test-support")]
fn restricted_role_route_intent() -> waddle_xmpp::ingress::IngressEffectIntent {
    waddle_xmpp::ingress::IngressEffectIntent::RouteDirect {
        prepared: None,
        recipient: "restricted@example.test"
            .parse()
            .expect("valid recipient JID"),
        fanout: Vec::new(),
        route_identity: waddle_xmpp::ingress::EffectMessageIdentity::capture_ordinal(0),
    }
}

#[cfg(feature = "test-support")]
#[tokio::test]
async fn full_identity_receipt_writer_targets_real_tables_and_reconciles_commit_outcomes() {
    let _serial = CATALOG_GRANT_LOCK.lock().await;
    let Some(url) = test_url() else { return };
    let fixture = Fixture::new(url).await;
    let (config, key) = typed_authority_fixture(&fixture).await;
    for statement in [
        format!(
            "GRANT INSERT ON {}.ingress_messages TO {}",
            fixture.target, fixture.runtime
        ),
        format!(
            "GRANT UPDATE ON {}.ingress_protocol_epoch TO {}",
            fixture.target, fixture.runtime
        ),
        format!(
            "GRANT SELECT ON {}.ingress_effect_intents TO {}",
            fixture.target, fixture.runtime
        ),
    ] {
        sqlx::query(&statement)
            .execute(&fixture.admin)
            .await
            .expect("grant dark UoW writer fixture privileges");
    }
    let pool = attested_pool(
        fixture.runtime_options.clone(),
        config,
        1,
        Duration::from_secs(3),
    )
    .expect("one-slot attested receipt pool");
    let mut connection = pool
        .acquire_for_test()
        .await
        .expect("attested runtime checkout");
    set_runtime_temp_privilege(&fixture, true).await;
    sqlx::query(
        "CREATE TEMP TABLE ingress_effect_receipts \
         (message_key UUID, kind INTEGER, semantic_identity_hash BYTEA)",
    )
    .execute(&mut *connection)
    .await
    .expect("create persistent temporary receipt shadow");
    sqlx::query(
        "CREATE TEMP TABLE ingress_messages \
         (message_key UUID, digest_version INTEGER, digest BYTEA)",
    )
    .execute(&mut *connection)
    .await
    .expect("create persistent temporary message shadow");
    sqlx::query(&format!("SET search_path TO \"{}\"", fixture.target))
        .execute(&mut *connection)
        .await
        .expect("restore schema-only path to expose implicit TEMP lookup");
    for relation in ["ingress_effect_receipts", "ingress_messages"] {
        let shadow_schema: String = sqlx::query_scalar(&format!(
            "SELECT n.nspname FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE c.oid = pg_catalog.to_regclass('{relation}')"
        ))
        .fetch_one(&mut *connection)
        .await
        .expect("resolve persistent receipt TEMP shadow");
        assert!(shadow_schema.starts_with("pg_temp_"));
    }
    set_runtime_temp_privilege(&fixture, false).await;
    connection.return_to_pool().await;

    let database = waddle_server::test_support::database_from_attested_postgres_pool(
        "attested-receipt-writer",
        pool,
    );
    let writer_admin = PgPool::connect_with(fixture.admin_options.clone())
        .await
        .expect("schema-qualified receipt observer");

    // Checkout clears retained TEMP relations before the existing unqualified
    // message SQL runs in the attested transaction.
    let count_before = ingress_message_count(&writer_admin, &fixture.target).await;
    waddle_server::test_support::attested_uow_candidate_write(
        &database,
        LineageConfig {
            deployment_uuid: Some(fixture.lineage.deployment_uuid),
            action: None,
        },
        uuid::Uuid::new_v4(),
    )
    .await
    .expect("prepared UoW message write");
    assert_eq!(
        ingress_message_count(&writer_admin, &fixture.target).await,
        count_before + 1,
        "message write lands in the attested schema"
    );

    // A lost successful pooled COMMIT acknowledgement is resolved only by a
    // fresh attested read of the exact receipt key. Pool size one proves the
    // write transaction is committed before that readback checks out again.
    waddle_server::test_support::attested_pooled_receipt_write_after_lost_ack(
        &database,
        key,
        EffectReceiptKind::from_storage(1),
        &[1_u8; 32],
    )
    .await
    .expect("exact-key readback confirms committed pooled receipt");

    let (present, complete, key_count) = waddle_server::test_support::attested_uow_receipt_write(
        &database,
        LineageConfig {
            deployment_uuid: Some(fixture.lineage.deployment_uuid),
            action: None,
        },
        key,
        EffectReceiptKind::from_storage(1),
        &[1_u8; 32],
    )
    .await
    .expect("caller-owned UoW receipt write and read");
    assert!(present);
    assert!(complete);
    assert_eq!(key_count, 1);

    let target_receipt_count: i64 = sqlx::query_scalar(&format!(
        "SELECT count(*) FROM \"{}\".ingress_effect_receipts WHERE message_key = $1",
        fixture.target
    ))
    .bind(key.to_storage())
    .fetch_one(&writer_admin)
    .await
    .expect("read target receipt");
    assert_eq!(target_receipt_count, 1, "same key is idempotent");
    let shadow_observer = database.guard().await.expect("attested shadow observer");
    let mut shadow_rows = shadow_observer
        .query(
            "SELECT pg_catalog.to_regclass('pg_temp.ingress_effect_receipts') IS NULL, \
                pg_catalog.to_regclass('pg_temp.ingress_messages') IS NULL",
            (),
        )
        .await
        .expect("inspect discarded temporary shadows");
    let shadow_row = shadow_rows
        .next()
        .await
        .expect("read shadow absence")
        .expect("shadow absence row");
    let shadow_receipts_cleared: bool = shadow_row.get(0).expect("receipt shadow absence");
    let shadow_messages_cleared: bool = shadow_row.get(1).expect("message shadow absence");
    assert!(
        shadow_receipts_cleared,
        "checkout discards the receipt TEMP shadow"
    );
    assert!(
        shadow_messages_cleared,
        "checkout discards the message TEMP shadow"
    );

    let failed_key = MessageKey::from_storage(uuid::Uuid::new_v4());
    let failed_hash = [9_u8; 32];
    let mut seed = fixture
        .admin
        .begin()
        .await
        .expect("seed failed-commit intent");
    sqlx::query(&format!(
        "LOCK TABLE ONLY \"{}\".ingress_protocol_epoch IN ACCESS SHARE MODE",
        fixture.target
    ))
    .execute(&mut *seed)
    .await
    .expect("seed epoch relation prelock");
    sqlx::query(
        "SELECT set_config('waddle.protocol_epoch', '0', true), \
                 set_config('waddle.protocol_epoch_xid', pg_current_xact_id()::text, true)",
    )
    .execute(&mut *seed)
    .await
    .expect("seed V1009 proof");
    sqlx::query(&format!(
        "INSERT INTO \"{}\".ingress_messages \
         (message_key, digest_version, digest) VALUES ($1, 1, $2)",
        fixture.target
    ))
    .bind(failed_key.to_storage())
    .bind([7_u8; 32].as_slice())
    .execute(&mut *seed)
    .await
    .expect("seed failed-commit message");
    sqlx::query(&format!(
        "INSERT INTO \"{}\".ingress_effect_intents \
         (message_key, effect_ordinal, kind, semantic_identity_hash, payload_version, payload) \
         VALUES ($1, 1, 2, $2, 1, $3)",
        fixture.target
    ))
    .bind(failed_key.to_storage())
    .bind(failed_hash.as_slice())
    .bind(Vec::<u8>::new())
    .execute(&mut *seed)
    .await
    .expect("seed failed-commit intent");
    seed.commit()
        .await
        .expect("commit failed-commit fixture rows");

    let function = format!("\"{}\".fail_receipt_commit", fixture.target);
    let trigger = "fail_receipt_commit";
    sqlx::query(&format!(
        "CREATE FUNCTION {function}() RETURNS trigger LANGUAGE plpgsql AS $$ \
         BEGIN RAISE EXCEPTION 'forced deferred receipt commit failure'; END $$"
    ))
    .execute(&writer_admin)
    .await
    .expect("create deferred commit failure function");
    sqlx::query(&format!(
        "CREATE CONSTRAINT TRIGGER {trigger} AFTER INSERT ON \"{}\".ingress_effect_receipts \
         DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION {function}()",
        fixture.target
    ))
    .execute(&writer_admin)
    .await
    .expect("create deferred receipt commit failure");
    let failed = waddle_server::ingress_uow::EffectReceiptRepository::record_receipt_pooled(
        &database,
        failed_key,
        EffectReceiptKind::from_storage(2),
        &failed_hash,
    )
    .await;
    assert!(
        matches!(
            &failed,
            Err(waddle_server::ingress_uow::IngressUowError::Substrate(
                IngressSubstrateError::ReceiptCommitIndeterminate
            ))
        ),
        "expected absent failed receipt to remain indeterminate, got {failed:?}"
    );
    let failed_count: i64 = sqlx::query_scalar(&format!(
        "SELECT count(*) FROM \"{}\".ingress_effect_receipts WHERE message_key = $1",
        fixture.target
    ))
    .bind(failed_key.to_storage())
    .fetch_one(&writer_admin)
    .await
    .expect("confirm failed transaction has no committed receipt");
    assert_eq!(failed_count, 0, "absence remains indeterminate");
    sqlx::query(&format!(
        "DROP TRIGGER {trigger} ON \"{}\".ingress_effect_receipts",
        fixture.target
    ))
    .execute(&writer_admin)
    .await
    .expect("drop deferred receipt trigger");
    sqlx::query(&format!("DROP FUNCTION {function}()"))
        .execute(&writer_admin)
        .await
        .expect("drop deferred receipt function");

    drop(database);
    writer_admin.close().await;
    fixture.cleanup().await;
}

/// Exercise the actual readiness registry on a physically attested main lane.
/// A checkout refusal can surface as an ambiguous timeout, so neither it nor a
/// saturated lane may reuse an earlier success.
#[cfg(feature = "test-support")]
#[tokio::test]
async fn attested_main_lineage_registry_refuses_drift_and_recovers_after_timeout() {
    use futures::FutureExt;
    let _serial = CATALOG_GRANT_LOCK.lock().await;
    let Some(url) = test_url() else { return };
    let fixture = Fixture::new(url).await;
    let result = std::panic::AssertUnwindSafe(attested_main_registry_case(&fixture))
        .catch_unwind()
        .await;
    fixture.cleanup().await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[cfg(feature = "test-support")]
async fn attested_main_registry_case(fixture: &Fixture) {
    use waddle_server::db::lineage::{
        DurableStore, LineageRegistry, LineageRegistryBuilder, LineageStatus,
    };

    async fn report(
        registry: &LineageRegistry,
        config: &LineageConfig,
    ) -> waddle_server::db::lineage::LineageReport {
        registry.attest(config, true, Duration::from_secs(2)).await
    }
    async fn assert_ready(registry: &LineageRegistry, config: &LineageConfig) {
        let result = report(registry, config).await;
        assert!(
            result.is_attested(),
            "expected attested: {:?}",
            result.failures()
        );
    }
    async fn assert_unavailable(registry: &LineageRegistry, config: &LineageConfig) {
        let result = report(registry, config).await;
        assert!(
            !result.is_attested(),
            "a prior success must not hide attestation refusal"
        );
        assert!(result
            .failures()
            .iter()
            .any(|(store, status)| *store == DurableStore::Global
                && matches!(
                    status,
                    LineageStatus::ProbeTimeout
                        | LineageStatus::ProbeError
                        | LineageStatus::VerificationFailed
                )));
    }

    let installed = install(
        &fixture.installer_options,
        fixture.config(),
        fixture.operation_id,
    )
    .await
    .expect("install trusted attestor");
    sqlx::query(&format!(
        "GRANT SELECT ON {}._lineage TO {}",
        fixture.target, fixture.runtime
    ))
    .execute(&fixture.admin)
    .await
    .expect("grant runtime lineage read");
    let can_read_system: bool = sqlx::query_scalar("SELECT pg_catalog.has_function_privilege($1, 'pg_catalog.pg_control_system()'::pg_catalog.regprocedure, 'EXECUTE')")
        .bind(&fixture.runtime).fetch_one(&fixture.admin).await.expect("runtime control privilege");
    assert!(
        !can_read_system,
        "the runtime must use the trusted attestor"
    );
    let pool = attested_pool(
        fixture.runtime_options.clone(),
        installed,
        1,
        Duration::from_secs(3),
    )
    .expect("attested pool");
    let database =
        waddle_server::test_support::database_from_attested_postgres_pool("readiness", pool);
    let config = LineageConfig {
        deployment_uuid: Some(fixture.lineage.deployment_uuid),
        action: None,
    };
    let mut builder = LineageRegistryBuilder::default();
    builder.register_database(DurableStore::Global, database.clone());
    let registry = builder.seal();
    assert_ready(&registry, &config).await;

    // The legacy SQL still cannot read the control function. The registry's
    // successful attestation came through the exact restricted pool instead.
    assert!(matches!(
        lineage::verify(&database, &config).await,
        Err(DatabaseError::Lineage(
            lineage::LineageError::SystemIdentifierUnavailable
        ))
    ));
    let wrong = LineageConfig {
        deployment_uuid: Some(DeploymentUuid(uuid::Uuid::new_v4())),
        action: None,
    };
    let result = report(&registry, &wrong).await;
    assert_eq!(
        result.failures(),
        &[(DurableStore::Global, LineageStatus::DeploymentUuidMismatch)]
    );
    assert_ready(&registry, &config).await;
    let operator_action = LineageConfig {
        deployment_uuid: config.deployment_uuid,
        action: Some(lineage::LineageAction::Enroll),
    };
    let result = report(&registry, &operator_action).await;
    assert_eq!(
        result.failures(),
        &[(DurableStore::Global, LineageStatus::VerificationFailed)]
    );
    assert_ready(&registry, &config).await;

    let attacker = format!("readiness_shadow_{}", uuid::Uuid::new_v4().simple());
    sqlx::query(&format!("CREATE SCHEMA {attacker}"))
        .execute(&fixture.admin)
        .await
        .expect("hostile schema");
    sqlx::query(&format!(
        "CREATE TABLE {attacker}._lineage (LIKE {}._lineage INCLUDING ALL)",
        fixture.target
    ))
    .execute(&fixture.admin)
    .await
    .expect("hostile lineage");
    sqlx::query(&format!(
        "INSERT INTO {attacker}._lineage SELECT * FROM {}._lineage",
        fixture.target
    ))
    .execute(&fixture.admin)
    .await
    .expect("forged row");
    sqlx::query(&format!("UPDATE {attacker}._lineage SET lineage_uuid = $1"))
        .bind(uuid::Uuid::new_v4().to_string())
        .execute(&fixture.admin)
        .await
        .expect("forged identity");
    sqlx::query(&format!(
        "GRANT USAGE ON SCHEMA {attacker} TO {}",
        fixture.runtime
    ))
    .execute(&fixture.admin)
    .await
    .expect("hostile schema usage");
    sqlx::query(&format!(
        "GRANT SELECT ON {attacker}._lineage TO {}",
        fixture.runtime
    ))
    .execute(&fixture.admin)
    .await
    .expect("hostile lineage access");
    database
        .guard()
        .await
        .expect("poison guard")
        .execute(
            &format!("SET search_path = {attacker}, {}", fixture.target),
            (),
        )
        .await
        .expect("poison returned session");
    assert_ready(&registry, &config).await;

    sqlx::query(&format!(
        "ALTER TABLE {}._lineage RENAME TO hidden_readiness_lineage",
        fixture.target
    ))
    .execute(&fixture.admin)
    .await
    .expect("hide trusted lineage");
    assert_unavailable(&registry, &config).await;
    sqlx::query(&format!(
        "ALTER TABLE {}.hidden_readiness_lineage RENAME TO _lineage",
        fixture.target
    ))
    .execute(&fixture.admin)
    .await
    .expect("restore trusted lineage");
    assert_ready(&registry, &config).await;

    sqlx::query(&format!(
        "UPDATE {}._lineage SET lineage_uuid = $1 WHERE id = 1",
        fixture.target
    ))
    .bind(uuid::Uuid::new_v4().to_string())
    .execute(&fixture.admin)
    .await
    .expect("alter trusted identity");
    assert_unavailable(&registry, &config).await;
    sqlx::query(&format!(
        "UPDATE {}._lineage SET lineage_uuid = $1 WHERE id = 1",
        fixture.target
    ))
    .bind(fixture.lineage.lineage_uuid.to_string())
    .execute(&fixture.admin)
    .await
    .expect("restore trusted identity");
    assert_ready(&registry, &config).await;

    sqlx::query(&format!(
        "REVOKE SELECT ON {}._lineage FROM {}",
        fixture.target, fixture.runtime
    ))
    .execute(&fixture.admin)
    .await
    .expect("revoke runtime lineage read");
    let result = report(&registry, &config).await;
    assert_eq!(
        result.failures(),
        &[(DurableStore::Global, LineageStatus::VerificationFailed)]
    );
    sqlx::query(&format!(
        "GRANT SELECT ON {}._lineage TO {}",
        fixture.target, fixture.runtime
    ))
    .execute(&fixture.admin)
    .await
    .expect("restore runtime lineage read");
    assert_ready(&registry, &config).await;

    sqlx::query(&format!(
        "REVOKE EXECUTE ON FUNCTION {}.read_physical_identity() FROM {}",
        fixture.trusted, fixture.runtime
    ))
    .execute(&fixture.admin)
    .await
    .expect("revoke attestor");
    assert_unavailable(&registry, &config).await;
    sqlx::query(&format!(
        "GRANT EXECUTE ON FUNCTION {}.read_physical_identity() TO {}",
        fixture.trusted, fixture.runtime
    ))
    .execute(&fixture.admin)
    .await
    .expect("restore attestor");
    assert_ready(&registry, &config).await;

    sqlx::query(&format!(
        "GRANT TEMPORARY ON DATABASE {} TO {}",
        fixture.database_name, fixture.runtime
    ))
    .execute(&fixture.admin)
    .await
    .expect("grant forbidden TEMP");
    assert_unavailable(&registry, &config).await;
    sqlx::query(&format!(
        "REVOKE TEMPORARY ON DATABASE {} FROM {}",
        fixture.database_name, fixture.runtime
    ))
    .execute(&fixture.admin)
    .await
    .expect("revoke forbidden TEMP");
    assert_ready(&registry, &config).await;

    // Hold the only main-lane transaction beyond the readiness deadline. The
    // cancelled checkout must not reuse last_good or leak the admission permit.
    let held = database.begin().await.expect("hold main admission");
    let saturated = registry
        .attest(&config, true, Duration::from_millis(75))
        .await;
    assert_eq!(
        saturated.failures(),
        &[(DurableStore::Global, LineageStatus::ProbeTimeout)]
    );
    drop(held);
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if report(&registry, &config).await.is_attested() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("main lane becomes available after cancellation");
    assert_ready(&registry, &config).await;

    // Block the attestor itself, not just admission to the pool. Cancelling
    // that in-flight checkout must release capacity after the lock is gone.
    let mut blocker = fixture.admin.begin().await.expect("begin lock holder");
    sqlx::query(&format!(
        "LOCK TABLE {}._lineage IN ACCESS EXCLUSIVE MODE",
        fixture.target
    ))
    .execute(&mut *blocker)
    .await
    .expect("block physical attestation");
    let (blocked, observed) = tokio::join!(
        registry.attest(&config, true, Duration::from_secs(2)),
        tokio::time::timeout(Duration::from_millis(1500), async {
            loop {
                let waiting: Option<i32> = sqlx::query_scalar(
                    "SELECT pid FROM pg_catalog.pg_stat_activity \
                     WHERE datname = $1 AND usename = $2 AND wait_event_type = 'Lock'",
                )
                .bind(&fixture.database_name)
                .bind(&fixture.runtime)
                .fetch_optional(&fixture.admin)
                .await
                .expect("observe attestation wait");
                if let Some(pid) = waiting {
                    break pid;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
    );
    let blocked_pid = observed.expect("attestation reaches the blocked PostgreSQL operation");
    assert_eq!(
        blocked.failures(),
        &[(DurableStore::Global, LineageStatus::ProbeTimeout)]
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let present: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_catalog.pg_stat_activity WHERE pid = $1)",
            )
            .bind(blocked_pid)
            .fetch_one(&fixture.admin)
            .await
            .expect("observe cancelled attestation");
            if !present {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("cancelled attestation releases its blocked operation");
    blocker.rollback().await.expect("release attestation lock");
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if report(&registry, &config).await.is_attested() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("main lane recovers after in-flight cancellation");
}

#[cfg(feature = "test-support")]
#[tokio::test]
async fn attested_control_plane_lineage_registry_uses_its_restricted_pool() {
    use futures::FutureExt;
    let _serial = CATALOG_GRANT_LOCK.lock().await;
    let Some(url) = test_url() else { return };
    let fixture = Fixture::new(url).await;
    let result = std::panic::AssertUnwindSafe(attested_control_plane_registry_case(&fixture))
        .catch_unwind()
        .await;
    fixture.cleanup().await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[cfg(feature = "test-support")]
async fn attested_control_plane_registry_case(fixture: &Fixture) {
    use waddle_server::db::lineage::{
        ControlPlaneLineageAttestor, DurableStore, LineageAttestor, LineageRegistryBuilder,
        LineageStatus,
    };

    let installed = install(
        &fixture.installer_options,
        fixture.config(),
        fixture.operation_id,
    )
    .await
    .expect("install restricted physical attestor");
    sqlx::query(&format!(
        "GRANT SELECT ON {}._lineage TO {}",
        fixture.target, fixture.runtime
    ))
    .execute(&fixture.admin)
    .await
    .expect("grant restricted runtime lineage read");
    let can_read_system: bool = sqlx::query_scalar(
        "SELECT pg_catalog.has_function_privilege($1, \
         'pg_catalog.pg_control_system()'::pg_catalog.regprocedure, 'EXECUTE')",
    )
    .bind(&fixture.runtime)
    .fetch_one(&fixture.admin)
    .await
    .expect("inspect restricted runtime privilege");
    assert!(
        !can_read_system,
        "runtime must not execute pg_control_system"
    );

    let database_pool = waddle_server::test_support::database_pool_from_attested_postgres_pools(
        "attested control-plane readiness",
        attested_pool(
            fixture.runtime_options.clone(),
            installed.clone(),
            2,
            Duration::from_secs(3),
        )
        .expect("attested main pool"),
        Some((
            attested_pool(
                fixture.runtime_options.clone(),
                installed.clone(),
                1,
                Duration::from_secs(3),
            )
            .expect("attested control-plane pool"),
            1,
        )),
        1,
        1,
    )
    .await
    .expect("paired attested pools");
    let database = database_pool.global().clone();
    let config = LineageConfig {
        deployment_uuid: Some(fixture.lineage.deployment_uuid),
        action: None,
    };
    let mut builder = LineageRegistryBuilder::default();
    builder.register_database(DurableStore::Global, database.clone());
    builder.register_control_plane(DurableStore::ControlPlane, database.clone());
    let registry = builder.seal();
    let initial = registry.attest(&config, true, Duration::from_secs(3)).await;
    assert!(
        initial.is_attested(),
        "both restricted pools attest: {:?}",
        initial.failures()
    );

    let wrong_deployment = LineageConfig {
        deployment_uuid: Some(DeploymentUuid(uuid::Uuid::new_v4())),
        action: None,
    };
    let report = registry
        .attest(&wrong_deployment, true, Duration::from_secs(3))
        .await;
    for store in [DurableStore::Global, DurableStore::ControlPlane] {
        assert!(report
            .failures()
            .contains(&(store, LineageStatus::DeploymentUuidMismatch)));
    }

    let operator_action = LineageConfig {
        deployment_uuid: config.deployment_uuid,
        action: Some(lineage::LineageAction::Enroll),
    };
    let report = registry
        .attest(&operator_action, true, Duration::from_secs(3))
        .await;
    for store in [DurableStore::Global, DurableStore::ControlPlane] {
        assert!(report
            .failures()
            .contains(&(store, LineageStatus::VerificationFailed)));
    }
    assert!(registry
        .attest(&config, true, Duration::from_secs(3))
        .await
        .is_attested());

    // An attested main pool without an attested control-plane capability must
    // fail closed before the legacy privileged verifier can be considered.
    let main_only = waddle_server::test_support::database_from_attested_postgres_pool(
        "missing attested control plane",
        attested_pool(
            fixture.runtime_options.clone(),
            installed.clone(),
            1,
            Duration::from_secs(3),
        )
        .expect("attested main-only pool"),
    );
    let error = ControlPlaneLineageAttestor::new(main_only)
        .attest(&config)
        .await
        .expect_err("missing attested control-plane capability must refuse");
    assert!(matches!(
        error,
        DatabaseError::PhysicalAttestation(PhysicalAttestationError::Mismatch {
            field: "attested control-plane pool capability"
        })
    ));

    // Legacy raw PostgreSQL handles retain their existing control-plane
    // verifier and remain independent of the attested-pool capability path.
    let boundary_url = url_with_schema(&fixture.base_url, &fixture.target);
    let raw_database = Database::from_config(
        "legacy raw control-plane readiness",
        &DatabaseConfig::new(DatabaseDriver::Postgres, boundary_url).with_control_plane_pool(1),
    )
    .await
    .expect("legacy raw database with separate control-plane pool");
    assert_eq!(
        ControlPlaneLineageAttestor::new(raw_database)
            .attest(&config)
            .await
            .expect("legacy control-plane verifier"),
        fixture.lineage
    );

    // The c-plane pool has one slot. Hold it only after the registry has a
    // known-good result; global readiness must still pass while the c-plane
    // probe times out, and both lanes must recover after release.
    let marker = format!("p21_control_lineage_busy_{}", uuid::Uuid::new_v4());
    let query = format!("SELECT pg_catalog.pg_sleep(1) /* {marker} */");
    let slow_database = database.clone();
    let slow_control_plane = tokio::spawn(async move {
        slow_database
            .control_plane_guard()
            .await?
            .query(&query, ())
            .await?;
        Ok::<(), DatabaseError>(())
    });
    wait_for_active_query(&fixture.admin, &marker).await;
    let saturated = registry
        .attest(&config, true, Duration::from_millis(250))
        .await;
    assert_eq!(
        saturated.failures(),
        &[(DurableStore::ControlPlane, LineageStatus::ProbeTimeout)]
    );
    database
        .guard()
        .await
        .expect("main lane remains independently available")
        .query("SELECT 1", ())
        .await
        .expect("main query while control plane is saturated");
    slow_control_plane
        .await
        .expect("join held control-plane query")
        .expect("held control-plane query completes");
    let recovered = registry.attest(&config, true, Duration::from_secs(3)).await;
    assert!(
        recovered.is_attested(),
        "control-plane readiness recovers: {:?}",
        recovered.failures()
    );
}

#[cfg(feature = "test-support")]
#[path = "physical_attestation/retention.rs"]
mod retention_lab_tests;

#[path = "physical_attestation/observer.rs"]
mod operator_observer_tests;

#[cfg(feature = "test-support")]
#[path = "physical_attestation/owner_rejection_roles.rs"]
mod owner_rejection_roles;

#[cfg(feature = "test-support")]
#[path = "physical_attestation/shared_correctness.rs"]
mod shared_correctness;

#[cfg(feature = "test-support")]
#[path = "physical_attestation/pending_catalog_edge.rs"]
mod pending_catalog_edge;

#[cfg(feature = "test-support")]
#[path = "physical_attestation/pending_attach.rs"]
mod pending_attach;

#[cfg(feature = "test-support")]
#[path = "physical_attestation/sm_attach.rs"]
mod sm_attach;

#[cfg(feature = "test-support")]
#[path = "physical_attestation/inbox_startup.rs"]
mod inbox_startup;

#[cfg(feature = "test-support")]
#[path = "physical_attestation/mam_read.rs"]
mod mam_read;

#[cfg(feature = "test-support")]
#[path = "physical_attestation/call_teardown_attach.rs"]
mod call_teardown_attach;

#[cfg(feature = "test-support")]
#[path = "physical_attestation/restricted_ingress.rs"]
mod restricted_ingress_tests;

#[cfg(feature = "test-support")]
#[path = "physical_attestation/observer_quarantine.rs"]
mod observer_quarantine;

#[cfg(feature = "test-support")]
#[path = "physical_attestation/combined_restricted_profile.rs"]
mod combined_restricted_profile;

#[cfg(feature = "test-support")]
#[path = "physical_attestation/coverage_gap_gate.rs"]
mod coverage_gap_gate_tests;

#[cfg(feature = "test-support")]
#[path = "physical_attestation/pinned_hook.rs"]
mod pinned_hook_tests;

#[cfg(feature = "test-support")]
#[path = "physical_attestation/pinned_entry.rs"]
mod pinned_entry_tests;

#[cfg(feature = "test-support")]
#[path = "physical_attestation/runtime_startup.rs"]
mod runtime_startup_tests;

#[cfg(feature = "test-support")]
#[path = "physical_attestation/pinned_selected_entry.rs"]
mod pinned_selected_entry_tests;

#[cfg(feature = "test-support")]
#[path = "physical_attestation/pinned_receipt.rs"]
mod pinned_receipt_tests;

#[cfg(feature = "test-support")]
#[path = "physical_attestation/pinned_receipt_caller.rs"]
mod pinned_receipt_caller_tests;

#[cfg(feature = "test-support")]
#[path = "physical_attestation/pinned_mam_append.rs"]
mod pinned_mam_append_tests;
#[cfg(feature = "test-support")]
#[path = "physical_attestation/pinned_mam_lookup.rs"]
mod pinned_mam_lookup_tests;

#[cfg(feature = "test-support")]
#[path = "physical_attestation/pinned_catalog.rs"]
mod pinned_catalog_tests;

#[cfg(feature = "test-support")]
#[path = "physical_attestation/catalog_mutation_fence.rs"]
mod catalog_mutation_fence_tests;

#[cfg(feature = "test-support")]
#[path = "physical_attestation/sm_recipient_route_race.rs"]
mod sm_recipient_route_race_tests;

#[path = "physical_attestation/pinned_installer.rs"]
mod pinned_installer;
