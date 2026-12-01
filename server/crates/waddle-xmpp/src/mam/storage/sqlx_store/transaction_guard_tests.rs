use super::{
    lock_archive_sequence_on_sqlite_connection, store_archived_message_on_sqlite_connection,
    ArchiveExpectation, MamTxStoreError, MamTxStoreOutcome, SqlxMamStorage,
};
use jid::BareJid;
use sqlx::Connection;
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

fn assert_lock_refused(result: Result<(), crate::mam::MamSqlError>) {
    let error = result.expect_err("lock outside a transaction is refused");
    assert_eq!(
        error.to_string(),
        "MAM archive counter lock requires a caller-owned transaction"
    );
}

#[tokio::test]
async fn sqlite_bare_and_raw_begin_refuse_store_and_lock_without_writes() {
    let storage = SqlxMamStorage::open_in_memory().await.expect("MAM schema");
    let mut connection = storage
        .sqlite_pool()
        .expect("SQLite pool")
        .acquire()
        .await
        .expect("connection");
    let archive = archive("sqlite-bare");
    let message = message(&archive);

    assert_store_refused(
        store_archived_message_on_sqlite_connection(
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
        store_archived_message_on_sqlite_connection(
            &mut connection,
            &archive,
            &message,
            invalid_existing(),
        )
        .await,
    );
    assert_lock_refused(
        lock_archive_sequence_on_sqlite_connection(&mut connection, &archive).await,
    );

    sqlx::query("BEGIN")
        .execute(&mut *connection)
        .await
        .expect("raw BEGIN");
    assert!(
        !connection.is_in_transaction(),
        "raw BEGIN is not tracked by SQLx"
    );
    assert_store_refused(
        store_archived_message_on_sqlite_connection(
            &mut connection,
            &archive,
            &message,
            ArchiveExpectation::Fresh,
        )
        .await,
    );
    assert_lock_refused(
        lock_archive_sequence_on_sqlite_connection(&mut connection, &archive).await,
    );
    sqlx::query("ROLLBACK")
        .execute(&mut *connection)
        .await
        .expect("raw rollback");
    let (messages, counters): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM main.mam_messages), \
                (SELECT COUNT(*) FROM main.mam_archive_sequences)",
    )
    .fetch_one(&mut *connection)
    .await
    .expect("counts after refusal");
    assert_eq!((messages, counters), (0, 0));
}

#[tokio::test]
async fn sqlite_managed_transaction_keeps_store_and_ordered_locks_atomic() {
    let storage = SqlxMamStorage::open_in_memory().await.expect("MAM schema");
    let mut connection = storage
        .sqlite_pool()
        .expect("SQLite pool")
        .acquire()
        .await
        .expect("connection");
    let mut archives = [archive("z"), archive("a")];
    archives.sort();
    let message = message(&archives[0]);
    let mut tx = connection.begin().await.expect("tracked transaction");
    for archive in &archives {
        lock_archive_sequence_on_sqlite_connection(&mut tx, archive)
            .await
            .expect("ordered lock");
    }
    let inserted = store_archived_message_on_sqlite_connection(
        &mut tx,
        &archives[0],
        &message,
        ArchiveExpectation::Fresh,
    )
    .await
    .expect("fresh store");
    let MamTxStoreOutcome::Inserted { stanza_id, ordinal } = inserted else {
        panic!("fresh insert expected")
    };
    assert_eq!(
        store_archived_message_on_sqlite_connection(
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
    let (messages, counters): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM main.mam_messages), \
                (SELECT COUNT(*) FROM main.mam_archive_sequences)",
    )
    .fetch_one(&mut *tx)
    .await
    .expect("within-transaction counts");
    assert_eq!((messages, counters), (1, 2));
    tx.rollback().await.expect("rollback");
    let (messages, counters): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM main.mam_messages), \
                (SELECT COUNT(*) FROM main.mam_archive_sequences)",
    )
    .fetch_one(&mut *connection)
    .await
    .expect("counts after rollback");
    assert_eq!((messages, counters), (0, 0));
}
