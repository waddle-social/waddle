use crate::ingress_substrate::EnteredTransaction;
use uuid::Uuid;
use waddle_xmpp::ingress::{
    DeliveryKey, IngressOrdinal, MessageKey, ProtocolEpoch, SemanticDigest, SmIngressId,
    WireHandledCount,
};
use waddle_xmpp::pending_delivery::SmSessionId;

use super::{
    CanonicalMessageRepository, DeliveryEffectRepository, FrontierOutcome, IngressFencing,
    IngressUnitOfWork, IngressUowError, SmIngressRepository, SmIngressStreamRepository,
};
use crate::config::LineageConfig;
use crate::db::{lineage, Database, DatabaseConfig, DatabaseDriver, IntoParams, MigrationRunner};
use crate::ingress_substrate::MessageEnvelope;

#[tokio::test]
async fn sqlite_open_verifies_lineage_and_protocol_epoch() {
    let (db, uow) = sqlite_fixture("sqlite_open").await;
    let mut transaction = uow.begin().await.expect("begin SQLite UoW");
    assert!(matches!(transaction.fencing(), IngressFencing::SingleNode));
    assert_eq!(transaction.protocol_epoch(), ProtocolEpoch::ZERO);
    transaction
        .set_local_timeouts(100, 250)
        .await
        .expect("SQLite timeout no-op");
    transaction.commit().await.expect("commit SQLite UoW");
    let conn = db.guard().await.expect("SQLite guard");
    conn.execute(
        "UPDATE ingress_protocol_epoch SET epoch = 3, activated_at = '2026-09-06T00:00:00Z', lineage_uuid = '018f47b2-4b2e-7a3a-9a4c-52a5a6a90001' WHERE id = 1",
        (),
    )
    .await
    .expect("set unsupported epoch");
    drop(conn);
    assert!(matches!(
        uow.begin().await,
        Err(IngressUowError::EpochUnsupported { .. })
    ));
    let conn = db.guard().await.expect("SQLite guard");
    conn.execute(
        "UPDATE ingress_protocol_epoch SET epoch = 0, activated_at = NULL, lineage_uuid = NULL WHERE id = 1",
        (),
    )
    .await
    .expect("restore epoch");
    conn.execute("DELETE FROM _lineage", ())
        .await
        .expect("remove lineage");
    drop(conn);
    // A private in-memory SQLite database is ephemeral: nothing outlives the
    // process, so a missing lineage row is the expected classification, not
    // a failed attestation.
    let transaction = uow
        .begin()
        .await
        .expect("ephemeral database begins without a lineage row");
    assert!(matches!(
        transaction.lineage(),
        super::IngressLineage::Ephemeral
    ));
}

#[tokio::test]
async fn sqlite_spanning_proof_commits_exact_cross_repository_values() {
    let (_, uow) = sqlite_fixture("sqlite_spanning").await;
    let key = MessageKey::new();
    let stream = SmSessionId::new("sqlite-spanning-stream");
    let mut message = xmpp_parsers::message::Message::new(Some(
        "juliet@example.com"
            .parse::<jid::Jid>()
            .expect("recipient jid"),
    ));
    message.type_ = xmpp_parsers::message::MessageType::Chat;
    message
        .bodies
        .insert(xmpp_parsers::message::Lang::new(), "spanning".to_string());
    let envelope = MessageEnvelope::new(message);
    let mut transaction = uow.begin().await.expect("begin SQLite spanning UoW");
    let id = SmIngressStreamRepository::mint(&mut transaction, &stream)
        .await
        .expect("mint stream");
    CanonicalMessageRepository::record_message(&mut transaction, key, &digest(42), Some(&envelope))
        .await
        .expect("record envelope");
    SmIngressRepository::insert_sm_ref(
        &mut transaction,
        id,
        IngressOrdinal::FIRST,
        WireHandledCount::from_storage(7),
        key,
    )
    .await
    .expect("bind wire count");
    DeliveryEffectRepository::record(&mut transaction, DeliveryKey::new(), key)
        .await
        .expect("record delivery");
    assert_eq!(
        SmIngressStreamRepository::advance_frontier(
            &mut transaction,
            id,
            IngressOrdinal::FIRST,
            WireHandledCount::from_storage(7)
        )
        .await
        .expect("advance frontier"),
        FrontierOutcome::Advanced
    );
    transaction.commit().await.expect("commit spanning writes");
    let mut transaction = uow.begin().await.expect("read committed values");
    assert_eq!(
        CanonicalMessageRepository::load_envelope(&mut transaction, key)
            .await
            .expect("load envelope"),
        Some(envelope)
    );
    assert_eq!(
        SmIngressRepository::lookup_wire_binding(
            &mut transaction,
            id,
            WireHandledCount::from_storage(7)
        )
        .await
        .expect("load binding"),
        Some((key, IngressOrdinal::FIRST))
    );
    assert_eq!(
        SmIngressStreamRepository::load_stream_checkpoint(&mut transaction, id)
            .await
            .expect("load checkpoint"),
        Some(WireHandledCount::from_storage(7))
    );
    assert_eq!(
        SmIngressStreamRepository::lock_single_node(&mut transaction, &stream)
            .await
            .expect("lock single-node stream"),
        Some((id, 1))
    );
    SmIngressStreamRepository::flush_checkpoint(
        &mut transaction,
        id,
        WireHandledCount::from_storage(8),
    )
    .await
    .expect("flush deferred checkpoint");
    transaction.commit().await.expect("commit checkpoint flush");
    let mut transaction = uow.begin().await.expect("read flushed checkpoint");
    assert_eq!(
        SmIngressStreamRepository::load_stream_checkpoint(&mut transaction, id)
            .await
            .expect("load flushed checkpoint"),
        Some(WireHandledCount::from_storage(8))
    );
    transaction.commit().await.expect("finish committed reads");
}

#[tokio::test]
async fn sqlite_dropping_uow_rolls_back_spanning_writes() {
    let (db, uow) = sqlite_fixture("sqlite_rollback").await;
    let key = MessageKey::new();
    {
        let mut transaction = uow.begin().await.expect("begin SQLite rollback UoW");
        let id = SmIngressStreamRepository::mint(
            &mut transaction,
            &SmSessionId::new("sqlite-rollback-stream"),
        )
        .await
        .expect("mint stream");
        CanonicalMessageRepository::record_message(&mut transaction, key, &digest(42), None)
            .await
            .expect("record message");
        SmIngressRepository::insert_sm_ref(
            &mut transaction,
            id,
            IngressOrdinal::FIRST,
            WireHandledCount::from_storage(1),
            key,
        )
        .await
        .expect("bind wire count");
        DeliveryEffectRepository::record(&mut transaction, DeliveryKey::new(), key)
            .await
            .expect("record delivery");
        SmIngressStreamRepository::advance_frontier(
            &mut transaction,
            id,
            IngressOrdinal::FIRST,
            WireHandledCount::from_storage(1),
        )
        .await
        .expect("advance frontier");
    }
    let conn = db.guard().await.expect("read rolled back rows");
    let mut rows = conn.query("SELECT (SELECT COUNT(*) FROM ingress_messages) + (SELECT COUNT(*) FROM ingress_sm_streams) + (SELECT COUNT(*) FROM ingress_sm_refs) + (SELECT COUNT(*) FROM ingress_deliveries)", ()).await.expect("count rolled back rows");
    let row = rows.next().await.expect("read count").expect("count row");
    assert_eq!(row.get::<i64>(0).expect("decode count"), 0);
}

async fn sqlite_fixture(name: &str) -> (Database, IngressUnitOfWork) {
    let db = Database::in_memory(name)
        .await
        .expect("open SQLite database");
    MigrationRunner::single()
        .run(&db)
        .await
        .expect("migrate SQLite database");
    let config = fixture_lineage_config();
    lineage::enroll(&db, &config)
        .await
        .expect("enroll SQLite lineage");
    let uow = IngressUnitOfWork::open(db.clone(), config).expect("open SQLite UoW");
    (db, uow)
}

#[tokio::test]
async fn epoch_one_uow_write_succeeds_and_raw_write_is_rejected() {
    let Some(fixture) = Fixture::open("guard_interaction").await else {
        return;
    };
    fixture.advance_epoch_to_one().await;
    let uow = fixture.uow();
    let mut transaction = uow.begin().await.expect("begin epoch-one uow");
    let message_key = MessageKey::new();
    CanonicalMessageRepository::record_message(&mut transaction, message_key, &digest(1), None)
        .await
        .expect("UoW carries epoch proof");
    transaction.commit().await.expect("commit UoW write");

    let raw = fixture
        .execute(
            "INSERT INTO ingress_messages (message_key, digest_version, digest) VALUES (?::uuid, ?, ?)",
            crate::db_params![MessageKey::new().to_storage().to_string(), 1_i64, vec![2_u8; 32]],
        )
        .await;
    assert!(raw.is_err(), "the V1009 trigger rejects unproven writes");
    let raw_stream = fixture
        .execute(
            "INSERT INTO ingress_sm_streams (sm_ingress_id, stream_id) VALUES (?::uuid, ?)",
            crate::db_params![
                SmIngressId::new().to_storage().to_string(),
                "raw-guard-stream".to_string()
            ],
        )
        .await;
    assert!(
        raw_stream.is_err(),
        "the V1010 stream guard rejects unproven writes"
    );
    let raw_intent = fixture
        .execute(
            "INSERT INTO ingress_effect_intents (message_key, effect_ordinal, kind, semantic_identity_hash, payload_version, payload) VALUES (?::uuid, 0, 0, ?, 1, ?)",
            crate::db_params![
                message_key.to_storage().to_string(),
                vec![0_u8; 32],
                vec![1_u8]
            ],
        )
        .await;
    assert!(
        raw_intent.is_err(),
        "the V1010 effect-intent guard rejects unproven writes"
    );
    fixture.close().await;
}

#[tokio::test]
async fn lineage_mismatch_and_missing_row_fail_closed() {
    let Some(fixture) = Fixture::open("lineage_negatives").await else {
        return;
    };
    let mismatch = LineageConfig {
        deployment_uuid: Some(
            "018f47b2-4b2e-7a3a-9a4c-52a5a6a90002"
                .parse()
                .expect("valid mismatch deployment UUID"),
        ),
        action: None,
    };
    let mismatch_uow =
        IngressUnitOfWork::open(fixture.db.clone(), mismatch).expect("open mismatch UoW");
    assert!(matches!(
        mismatch_uow.begin().await,
        Err(IngressUowError::Lineage(crate::db::DatabaseError::Lineage(
            lineage::LineageError::DeploymentUuidMismatch { .. }
        )))
    ));

    fixture
        .execute("DELETE FROM _lineage", ())
        .await
        .expect("delete lineage row");
    let uow = fixture.uow();
    assert!(matches!(
        uow.begin().await,
        Err(IngressUowError::Lineage(crate::db::DatabaseError::Lineage(
            lineage::LineageError::MissingRow
        )))
    ));
    fixture.close().await;
}

#[tokio::test]
async fn epoch_fence_accepts_live_zero_and_one_and_rejects_future_epoch() {
    let Some(fixture) = Fixture::open("epoch_fence").await else {
        return;
    };
    let transaction = fixture.begin().await;
    assert_eq!(transaction.protocol_epoch(), ProtocolEpoch::ZERO);
    transaction.commit().await.expect("commit epoch-zero proof");

    fixture.advance_epoch_to_one().await;
    let transaction = fixture.begin().await;
    assert_eq!(transaction.protocol_epoch(), ProtocolEpoch::from_storage(1));
    transaction.commit().await.expect("commit epoch-one proof");

    // Each call is its own transaction, so the guard sees two single steps.
    fixture.set_epoch(2).await;
    fixture.set_epoch(3).await;
    let uow = fixture.uow();
    assert!(matches!(
        uow.begin().await,
        Err(IngressUowError::EpochUnsupported {
            live,
            supported: _
        }) if live == ProtocolEpoch::from_storage(3)
    ));
    fixture.close().await;
}

#[tokio::test]
async fn effect_intents_reconcile_authorities_and_repair_omissions_sqlite() {
    let db = Database::in_memory("effect_reconciliation")
        .await
        .expect("SQLite");
    let mut transaction = EnteredTransaction::from_fixture_transaction(
        db.begin_immediate().await.expect("write transaction"),
    );
    transaction
        .execute_batch(
            "CREATE TABLE ingress_messages (message_key TEXT PRIMARY KEY, retention_eligible_at TEXT NULL,
                 envelope_version INTEGER NULL, envelope BLOB NULL);
         CREATE TABLE ingress_effect_intents (
             message_key TEXT NOT NULL REFERENCES ingress_messages(message_key),
             effect_ordinal INTEGER NOT NULL, kind INTEGER NOT NULL,
             semantic_identity_hash BLOB NOT NULL, payload_version INTEGER NOT NULL,
             payload BLOB NOT NULL, PRIMARY KEY(message_key, kind, semantic_identity_hash),
             UNIQUE(message_key, effect_ordinal));",
        )
        .await
        .expect("effect tables");
    let key = MessageKey::new();
    transaction
        .execute(
            "INSERT INTO ingress_messages(message_key) VALUES (?)",
            crate::db_params![key.to_storage().to_string()],
        )
        .await
        .expect("parent");
    assert_intent_reconciliation(&mut transaction, key).await;
    transaction.commit().await.expect("commit repaired effects");
}

async fn assert_intent_reconciliation(transaction: &mut EnteredTransaction<'_>, key: MessageKey) {
    use super::repositories::{EffectIntentRepository, ReconcileVerdict};
    use waddle_xmpp::ingress::{EffectMessageIdentity, IngressEffectIntent, IngressEffectKind};
    use waddle_xmpp_core::xep0359::StanzaId;
    let archive: jid::BareJid = "romeo@example.com".parse().expect("archive");
    let archived_at = chrono::DateTime::from_timestamp(1_753_617_600, 0).expect("timestamp");
    let original = IngressEffectIntent::ArchiveAuthoritative {
        archive: archive.clone(),
        by: archive.clone(),
        stanza_id: StanzaId::new("original", archive.clone().into()),
        archived_at,
        ordinal: None,
    };
    let route = IngressEffectIntent::RouteDirect {
        prepared: None,
        recipient: "juliet@example.com".parse().expect("recipient"),
        fanout: vec![
            "juliet@example.com/phone".parse().expect("fanout"),
            "juliet@example.com/laptop".parse().expect("fanout"),
        ],
        route_identity: EffectMessageIdentity::capture_ordinal(0),
    };
    assert_eq!(
        EffectIntentRepository::reconcile_on_transaction(
            transaction,
            key,
            &[original.clone(), original.clone()],
            false
        )
        .await
        .expect("first"),
        ReconcileVerdict::FirstCommit
    );
    assert_eq!(
        EffectIntentRepository::reconcile_on_transaction(
            transaction,
            key,
            std::slice::from_ref(&original),
            true
        )
        .await
        .expect("consistent"),
        ReconcileVerdict::Consistent
    );
    assert_eq!(
        EffectIntentRepository::reconcile_on_transaction(
            transaction,
            key,
            &[route.clone(), original.clone()],
            true
        )
        .await
        .expect("repair"),
        ReconcileVerdict::Repaired {
            inserted: vec![route.semantic_key()]
        }
    );
    let mut reverse = route.clone();
    if let IngressEffectIntent::RouteDirect { fanout, .. } = &mut reverse {
        fanout.reverse();
    }
    assert_eq!(
        EffectIntentRepository::reconcile_on_transaction(
            transaction,
            key,
            &[reverse, original.clone()],
            true
        )
        .await
        .expect("canonical recipient order"),
        ReconcileVerdict::Consistent
    );
    let changed = IngressEffectIntent::ArchiveAuthoritative {
        archive: archive.clone(),
        by: archive.clone(),
        stanza_id: StanzaId::new("changed", archive.into()),
        archived_at,
        ordinal: None,
    };
    let new_route = IngressEffectIntent::RouteDirect {
        prepared: None,
        recipient: "benvolio@example.com".parse().expect("recipient"),
        fanout: vec![],
        route_identity: EffectMessageIdentity::capture_ordinal(1),
    };
    assert_eq!(
        EffectIntentRepository::reconcile_on_transaction(
            transaction,
            key,
            &[new_route.clone(), changed.clone(), route.clone()],
            true
        )
        .await
        .expect("contradiction"),
        ReconcileVerdict::Contradiction {
            kind: IngressEffectKind::ArchiveAuthoritative,
            recorded: original.semantic_key(),
            planned: changed.semantic_key()
        }
    );
    let postgres = transaction.postgres_connection().is_some();
    let mut count = transaction
        .query(
            if postgres {
                "SELECT COUNT(*) FROM ingress_effect_intents WHERE message_key = ?::uuid"
            } else {
                "SELECT COUNT(*) FROM ingress_effect_intents WHERE message_key = ?"
            },
            crate::db_params![key.to_storage().to_string()],
        )
        .await
        .expect("count after contradiction");
    assert_eq!(
        count
            .next()
            .await
            .expect("count row")
            .expect("row")
            .get::<i64>(0)
            .expect("count"),
        2
    );
    drop(count);
    let mut drift = route.clone();
    if let IngressEffectIntent::RouteDirect { fanout, .. } = &mut drift {
        fanout.clear();
    }
    assert_eq!(
        EffectIntentRepository::reconcile_on_transaction(
            transaction,
            key,
            &[original.clone(), drift, new_route.clone()],
            true
        )
        .await
        .expect("recorded audience wins while omissions repair"),
        ReconcileVerdict::Divergent {
            kinds: vec![IngressEffectKind::RouteDirect]
        }
    );
    assert_eq!(
        EffectIntentRepository::reconcile_on_transaction(
            transaction,
            key,
            &[original.clone(), route.clone(), new_route],
            true
        )
        .await
        .expect("omission was repaired"),
        ReconcileVerdict::Consistent
    );
    assert_eq!(
        EffectIntentRepository::reconcile_on_transaction(
            transaction,
            key,
            &[original, route],
            true
        )
        .await
        .expect("recorded-only audience"),
        ReconcileVerdict::Divergent {
            kinds: vec![IngressEffectKind::RouteDirect]
        }
    );
    let postgres = transaction.postgres_connection().is_some();
    let mut rows = transaction.query(if postgres {
        "SELECT effect_ordinal::text FROM ingress_effect_intents WHERE message_key = ?::uuid ORDER BY effect_ordinal"
    } else {
        "SELECT CAST(effect_ordinal AS TEXT) FROM ingress_effect_intents WHERE message_key = ? ORDER BY effect_ordinal"
    }, crate::db_params![key.to_storage().to_string()]).await.expect("ordinals");
    let mut ordinals = Vec::new();
    while let Some(row) = rows.next().await.expect("row") {
        ordinals.push(row.get::<String>(0).expect("ordinal"));
    }
    assert_eq!(ordinals, ["0", "1", "2"]);
    assert!(matches!(
        EffectIntentRepository::reconcile_on_transaction(transaction, MessageKey::new(), &[], true)
            .await,
        Err(IngressUowError::EffectIntentMessageMissing)
    ));
}

struct Fixture {
    db: Database,
    uow: IngressUnitOfWork,
    admin: sqlx::PgPool,
    schema: String,
}

impl Fixture {
    async fn open(test_name: &str) -> Option<Self> {
        let Some(database_url) = waddle_ws_test_support::require_test_postgres_url() else {
            eprintln!("skipping: WADDLE_TEST_POSTGRES_URL not set (ingress uow)");
            return None;
        };
        let schema = format!(
            "waddle_test_ingress_uow_{test_name}_{}",
            Uuid::new_v4().simple()
        );
        let admin = sqlx::PgPool::connect(&database_url)
            .await
            .expect("connect postgres admin pool");
        sqlx::query(&format!("CREATE SCHEMA {schema}"))
            .execute(&admin)
            .await
            .expect("create isolated postgres schema");
        let schema_url = postgres_url_with_search_path(&database_url, &schema);
        let mut config = DatabaseConfig::new(DatabaseDriver::Postgres, schema_url.clone());
        config.pool_size = 10;
        let db = Database::from_config("ingress-uow-test", &config)
            .await
            .expect("open isolated postgres database");
        MigrationRunner::single()
            .run(&db)
            .await
            .expect("apply migrations to isolated schema");
        initialize_existing_store_schemas(&db, &schema_url).await;
        let lineage = fixture_lineage_config();
        lineage::enroll(&db, &lineage)
            .await
            .expect("enroll fixture lineage before UoW use");
        let uow = IngressUnitOfWork::open(db.clone(), lineage.clone()).expect("open fixture UoW");
        Some(Self {
            db,
            uow,
            admin,
            schema,
        })
    }

    fn uow(&self) -> IngressUnitOfWork {
        self.uow.clone()
    }

    async fn begin(&self) -> super::IngressUowTransaction<'_> {
        self.uow.begin().await.expect("begin fixture UoW")
    }

    async fn execute(
        &self,
        sql: &str,
        params: impl IntoParams,
    ) -> Result<u64, crate::db::DatabaseError> {
        let conn = self.db.guard().await?;
        conn.execute(sql, params).await
    }

    async fn set_epoch(&self, epoch: u32) {
        self.execute(
                "UPDATE ingress_protocol_epoch SET epoch = ?, activated_at = now(), lineage_uuid = ?::uuid WHERE id = 1",
                crate::db_params![
                    i64::from(epoch),
                    "8a1d35a6-5e5a-41f1-8e2e-b864e60a4a92".to_string(),
                ],
            )
            .await
            .expect("set live protocol epoch");
    }

    async fn advance_epoch_to_one(&self) {
        self.set_epoch(1).await;
    }

    async fn close(self) {
        let Self {
            db,
            uow,
            admin,
            schema,
            ..
        } = self;
        drop(uow);
        drop(db);
        sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
            .execute(&admin)
            .await
            .expect("drop isolated postgres schema");
    }
}

async fn initialize_existing_store_schemas(db: &Database, schema_url: &str) {
    let _ = db;
    crate::sm_persistence::DatabaseSmPersistence::open(Some(schema_url))
        .await
        .expect("initialize SM persistence schema");
    crate::inbox::DatabaseInboxStorage::open(Some(schema_url))
        .await
        .expect("initialize inbox schema");
    waddle_xmpp::mam::SqlxMamStorage::open(schema_url)
        .await
        .expect("initialize MAM schema");
}

fn fixture_lineage_config() -> LineageConfig {
    LineageConfig {
        deployment_uuid: Some(
            "018f47b2-4b2e-7a3a-9a4c-52a5a6a90001"
                .parse()
                .expect("valid fixture deployment UUID"),
        ),
        action: None,
    }
}

fn digest(byte: u8) -> SemanticDigest {
    SemanticDigest::from_storage(1, [byte; 32]).expect("valid fixture semantic digest")
}

fn postgres_url_with_search_path(database_url: &str, schema: &str) -> String {
    let mut url = url::Url::parse(database_url).expect("parse postgres URL");
    let retained: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(key, _)| key != "options")
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    url.query_pairs_mut()
        .clear()
        .extend_pairs(retained.iter().map(|(key, value)| (key, value)))
        .append_pair("options", &format!("-c search_path={schema}"));
    url.to_string()
}

/// Construct a repository transaction while the SQLite admission port is owned
/// by the parallel ingress cutover slice.
async fn sqlite_uow(db: &Database) -> IngressUnitOfWork {
    let config = fixture_lineage_config();
    lineage::enroll(db, &config)
        .await
        .expect("enroll sqlite lineage");
    IngressUnitOfWork::open(db.clone(), config).expect("open sqlite UoW")
}

async fn assert_inbox_projection_retries_apply_once(
    transaction: &mut super::IngressUowTransaction<'_>,
) {
    use waddle_xmpp::inbox::{ConversationKind, InboxEntry};
    let owner = "owner@example.com".parse().expect("owner");
    let peer: jid::BareJid = "peer@example.com".parse().expect("peer");
    let first_key = MessageKey::new();
    let second_key = MessageKey::new();
    CanonicalMessageRepository::record_message(transaction, first_key, &digest(11), None)
        .await
        .expect("record A");
    CanonicalMessageRepository::record_message(transaction, second_key, &digest(12), None)
        .await
        .expect("record B");
    let mut first = InboxEntry::new(peer.clone(), ConversationKind::Direct, "a", 10);
    first.thread_id = Some("thread".into());
    first.reply_count = 1;
    let mut second = InboxEntry::new(peer, ConversationKind::Direct, "b", 20);
    second.thread_id = first.thread_id.clone();
    second.reply_count = 1;
    super::InboxRepository::apply_once(transaction, first_key, &owner, first.clone(), true)
        .await
        .expect("project A");
    super::InboxRepository::apply_once(transaction, second_key, &owner, second, true)
        .await
        .expect("project B");
    let result = super::InboxRepository::apply_once(transaction, first_key, &owner, first, true)
        .await
        .expect("retry A projection");
    assert_eq!(result.last_stanza_id, "b");
    assert_eq!(result.last_updated, 20);
    assert_eq!(result.unread, 2);
    assert_eq!(result.reply_count, 2);
}

#[tokio::test]
async fn inbox_projection_a_b_retry_a_applies_once_postgres() {
    let Some(fixture) = Fixture::open("inbox_projection_once").await else {
        return;
    };
    let mut transaction = fixture.begin().await;
    assert_inbox_projection_retries_apply_once(&mut transaction).await;
    transaction.commit().await.expect("commit projections");
    fixture.close().await;
}

#[tokio::test]
async fn inbox_projection_a_b_retry_a_applies_once_sqlite() {
    let db = Database::in_memory("inbox_projection_once")
        .await
        .expect("open SQLite database");
    MigrationRunner::single()
        .run(&db)
        .await
        .expect("sqlite migrations");
    crate::inbox::DatabaseInboxStorage::from_database(db.clone())
        .await
        .expect("sqlite inbox");
    let uow = sqlite_uow(&db).await;
    let mut transaction = uow.begin().await.expect("begin sqlite UoW");
    // This exercises the existing delivery repository API, including the
    // dialect-aware substrate supplied by the parallel cutover slice.
    assert_inbox_projection_retries_apply_once(&mut transaction).await;
    transaction
        .commit()
        .await
        .expect("commit sqlite projections");
}

#[tokio::test]
async fn mam_repository_sqlite_preserves_recorded_identity_and_repair_timestamp() {
    use waddle_xmpp::mam::{
        ArchiveExpectation, ArchivedMessage, MamStorage, MamTxStoreOutcome, SqlxMamStorage,
    };
    use waddle_xmpp_core::xep0359::StanzaId;

    let db = Database::in_memory("mam_repository")
        .await
        .expect("open SQLite database");
    MigrationRunner::single()
        .run(&db)
        .await
        .expect("sqlite migrations");
    let storage = SqlxMamStorage::from_sqlite_pool(db.sqlite_pool().expect("sqlite pool").clone())
        .await
        .expect("sqlite MAM");
    let archive: jid::BareJid = "archive@example.com".parse().expect("archive");
    let mut message = ArchivedMessage::for_test(
        "sender@example.com/device".parse().expect("sender"),
        archive.clone().into(),
    );
    message.id = "recorded-mam-id".into();
    message.timestamp = chrono::DateTime::from_timestamp(1_700_000_000, 0).expect("timestamp");
    let stanza_id = StanzaId::new(message.id.clone(), archive.clone().into());
    let existing = ArchiveExpectation::Existing {
        ordinal: Some(waddle_xmpp::mam::ArchiveOrdinal::from_storage(1).expect("ordinal")),
        stanza_id: stanza_id.clone(),
        archived_at: message.timestamp,
    };
    let uow = sqlite_uow(&db).await;
    let mut transaction = uow.begin().await.expect("begin sqlite UoW");
    assert_eq!(
        super::MamArchiveRepository::store(
            &mut transaction,
            &archive,
            &message,
            ArchiveExpectation::Fresh
        )
        .await
        .expect("fresh row"),
        MamTxStoreOutcome::Inserted {
            stanza_id: stanza_id.clone(),
            ordinal: waddle_xmpp::mam::ArchiveOrdinal::from_storage(1).expect("ordinal"),
        }
    );
    assert!(matches!(
        super::MamArchiveRepository::store(
            &mut transaction,
            &archive,
            &message,
            ArchiveExpectation::Fresh
        )
        .await,
        Err(IngressUowError::MamStore(
            waddle_xmpp::mam::MamTxStoreError::Conflict { .. }
        ))
    ));
    message.id = "discarded-retry-id".into();
    message.timestamp = chrono::Utc::now();
    assert_eq!(
        super::MamArchiveRepository::store(&mut transaction, &archive, &message, existing.clone())
            .await
            .expect("existing row"),
        MamTxStoreOutcome::Existing {
            stanza_id: stanza_id.clone(),
            ordinal: waddle_xmpp::mam::ArchiveOrdinal::from_storage(1).expect("ordinal"),
        }
    );
    transaction
        .transaction_mut()
        .execute(
            "DELETE FROM mam_messages WHERE id = ?",
            crate::db_params![stanza_id.id.clone()],
        )
        .await
        .expect("simulate absent projection");
    assert_eq!(
        super::MamArchiveRepository::store(&mut transaction, &archive, &message, existing.clone())
            .await
            .expect("repair row"),
        MamTxStoreOutcome::Repaired {
            stanza_id: stanza_id.clone(),
            ordinal: waddle_xmpp::mam::ArchiveOrdinal::from_storage(1).expect("ordinal"),
        }
    );
    transaction.commit().await.expect("commit repair");
    let repaired = storage
        .get_message(&stanza_id.id)
        .await
        .expect("read repair")
        .expect("repaired row");
    let ArchiveExpectation::Existing { archived_at, .. } = existing else {
        unreachable!()
    };
    assert_eq!(repaired.timestamp, archived_at);
    assert_eq!(
        repaired.ordinal,
        Some(waddle_xmpp::mam::ArchiveOrdinal::from_storage(1).expect("ordinal"))
    );
    assert_eq!(repaired.id, stanza_id.id);
}

#[tokio::test]
async fn recorded_archive_ordinal_conflict_sqlite() {
    let (_db, uow) = sqlite_fixture("archive_ordinal_conflict").await;
    let mut tx = uow.begin().await.expect("ordinal transaction");
    assert_recorded_archive_ordinal_conflict(&mut tx).await;
    tx.commit().await.expect("commit ordinal authority");
}

async fn assert_recorded_archive_ordinal_conflict(tx: &mut super::IngressUowTransaction<'_>) {
    use super::{EffectIntentRepository, ReconcileVerdict};
    use waddle_xmpp::ingress::IngressEffectIntent;
    use waddle_xmpp::mam::ArchiveOrdinal;
    let key = MessageKey::new();
    CanonicalMessageRepository::record_message(tx, key, &digest(13), None)
        .await
        .expect("canonical message");
    let archive: jid::BareJid = "romeo@example.com".parse().expect("archive");
    let mut intent = IngressEffectIntent::ArchiveAuthoritative {
        archive: archive.clone(),
        by: archive.clone(),
        stanza_id: waddle_xmpp_core::xep0359::StanzaId::new("ordinal-authority", archive.into()),
        archived_at: chrono::Utc::now(),
        ordinal: None,
    };
    EffectIntentRepository::reconcile(tx, key, std::slice::from_ref(&intent), false)
        .await
        .expect("initial intent");
    let recorded = ArchiveOrdinal::from_storage(7).expect("recorded ordinal");
    let different = ArchiveOrdinal::from_storage(8).expect("different ordinal");
    EffectIntentRepository::record_archive_ordinal(tx, key, &intent.semantic_key(), recorded)
        .await
        .expect("finalize ordinal");
    let persisted = EffectIntentRepository::load(tx, key)
        .await
        .expect("recorded authority");
    assert!(
        matches!(&persisted[..], [IngressEffectIntent::ArchiveAuthoritative { ordinal: Some(value), .. }] if *value == recorded)
    );
    assert!(matches!(
        EffectIntentRepository::record_archive_ordinal(tx, key, &intent.semantic_key(), different).await,
        Err(IngressUowError::ArchiveOrdinalConflict { recorded: actual, stored })
            if actual == recorded && stored == different
    ));
    assert_eq!(
        EffectIntentRepository::load(tx, key)
            .await
            .expect("unchanged authority"),
        persisted
    );
    if let IngressEffectIntent::ArchiveAuthoritative { ordinal, .. } = &mut intent {
        *ordinal = Some(different);
    }
    assert!(matches!(
        EffectIntentRepository::reconcile(tx, key, &[intent], true)
            .await
            .expect("reconciliation verdict"),
        ReconcileVerdict::Contradiction { .. }
    ));
    assert_eq!(
        EffectIntentRepository::load(tx, key)
            .await
            .expect("unchanged contradiction"),
        persisted
    );
}
