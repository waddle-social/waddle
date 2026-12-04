use super::{
    lock_archive_sequence, store_archived_message, ArchiveExpectation, MamTxStoreError,
    MamTxStoreOutcome, TenantMamStorage,
};
use crate::mam::storage::{MamRow, MamSqlError, MamSqlExecutor, MamValue};
use async_trait::async_trait;
use jid::BareJid;
use waddle_tenancy::tenant_db::TxMode;
use waddle_tenancy::{TenantDb, TenantValue};
use waddle_xmpp_core::mam::ArchivedMessage;
use waddle_xmpp_core::xep0359::StanzaId;

fn archive(label: &str) -> BareJid {
    format!("{label}-{}@rooms.example", uuid::Uuid::now_v7())
        .parse()
        .expect("archive JID")
}

fn message(archive: &BareJid) -> ArchivedMessage {
    ArchivedMessage {
        id: uuid::Uuid::now_v7().to_string(),
        body: Some("transaction guard fixture".to_owned()),
        ..ArchivedMessage::for_test(
            "alice@example.com/device".parse().expect("sender JID"),
            archive.clone().into(),
        )
    }
}

fn invalid_existing() -> ArchiveExpectation {
    ArchiveExpectation::Existing {
        stanza_id: StanzaId::new("wrong-archive", archive("wrong").into()),
        archived_at: chrono::Utc::now(),
        ordinal: None,
    }
}

fn assert_store_refused(result: Result<MamTxStoreOutcome, MamTxStoreError>) {
    assert!(matches!(result, Err(MamTxStoreError::TransactionRequired)));
}

fn assert_lock_refused(result: Result<(), MamSqlError>) {
    let error = result.expect_err("lock outside a transaction is refused");
    assert_eq!(
        error.to_string(),
        "MAM archive counter lock requires a caller-owned transaction"
    );
}

/// Runs each statement in autocommit, outside any caller-owned transaction.
struct Autocommit(TenantDb);

#[async_trait]
impl MamSqlExecutor for Autocommit {
    fn in_transaction(&self) -> bool {
        false
    }

    async fn execute(&mut self, sql: &str, params: Vec<MamValue>) -> Result<u64, MamSqlError> {
        let params: Vec<TenantValue> = params
            .into_iter()
            .map(|value| match value {
                MamValue::Text(text) => TenantValue::Text(text),
                MamValue::Integer(number) => TenantValue::Integer(number),
                _ => TenantValue::Null,
            })
            .collect();
        Ok(self.0.execute(sql, params).await?)
    }

    async fn fetch_all(
        &mut self,
        _sql: &str,
        _params: Vec<MamValue>,
    ) -> Result<Vec<MamRow>, MamSqlError> {
        Err(MamSqlError::message("not used by the guard tests"))
    }
}

async fn counts(db: &TenantDb) -> (i64, i64) {
    let rows = db
        .query(
            "SELECT (SELECT COUNT(*) FROM main.mam_messages), \
                    (SELECT COUNT(*) FROM main.mam_archive_sequences)",
            Vec::<TenantValue>::new(),
        )
        .await
        .expect("counts");
    let row = rows.first().expect("count row");
    (row.i64(0).expect("messages"), row.i64(1).expect("counters"))
}

#[tokio::test]
async fn autocommit_executor_refuses_store_and_lock_without_writes() {
    let storage = TenantMamStorage::open_for_test().await.expect("MAM schema");
    let mut connection = Autocommit(storage.tenant_db().clone());
    let archive = archive("autocommit");
    let message = message(&archive);

    assert_store_refused(
        store_archived_message(
            &mut connection,
            &archive,
            &message,
            ArchiveExpectation::Fresh,
        )
        .await,
    );
    // This malformed expectation would otherwise fail in expected_message;
    // the transaction refusal must happen before that work as well.
    assert_store_refused(
        store_archived_message(&mut connection, &archive, &message, invalid_existing()).await,
    );
    assert_lock_refused(lock_archive_sequence(&mut connection, &archive).await);
    assert_eq!(counts(storage.tenant_db()).await, (0, 0));
}

#[tokio::test]
async fn managed_transaction_keeps_store_and_ordered_locks_atomic() {
    let storage = TenantMamStorage::open_for_test().await.expect("MAM schema");
    let mut archives = [archive("z"), archive("a")];
    archives.sort();
    let message = message(&archives[0]);
    let mut tx = storage
        .tenant_db()
        .begin(TxMode::Write)
        .await
        .expect("transaction");
    for archive in &archives {
        lock_archive_sequence(&mut tx, archive)
            .await
            .expect("ordered lock");
    }
    let inserted =
        store_archived_message(&mut tx, &archives[0], &message, ArchiveExpectation::Fresh)
            .await
            .expect("fresh store");
    let MamTxStoreOutcome::Inserted { stanza_id, ordinal } = inserted else {
        panic!("fresh insert expected")
    };
    assert_eq!(
        store_archived_message(
            &mut tx,
            &archives[0],
            &message,
            ArchiveExpectation::Existing {
                stanza_id: stanza_id.clone(),
                archived_at: message.timestamp,
                ordinal: Some(ordinal),
            },
        )
        .await
        .expect("existing replay"),
        MamTxStoreOutcome::Existing { stanza_id, ordinal }
    );
    let rows = tx
        .query(
            "SELECT (SELECT COUNT(*) FROM main.mam_messages), \
                    (SELECT COUNT(*) FROM main.mam_archive_sequences)",
            Vec::<TenantValue>::new(),
        )
        .await
        .expect("within-transaction counts");
    let row = rows.first().expect("count row");
    assert_eq!(
        (row.i64(0).expect("messages"), row.i64(1).expect("counters")),
        (1, 2)
    );
    tx.rollback().await.expect("rollback");
    assert_eq!(counts(storage.tenant_db()).await, (0, 0));
}
