use super::allocation::{
    allocate_sqlite, allocate_sqlite_sync, decode_ordinal, preserve_sqlite, preserve_sqlite_sync,
};
use super::decode::decode_message_row;
use super::schema::SELECT_COLUMNS;
use super::write::{
    find_origin_tombstone_sqlite, find_origin_tombstone_sqlite_sync,
    insert_sqlite_message_do_nothing_sync, insert_sqlite_message_on_connection, InsertConflict,
    MessageInsert,
};
use crate::mam::storage::{
    MamRow, MamSql, MamSqlError, MamSqlExecutor, MamSqlSyncExecutor, MamStorageError,
};
use chrono::{DateTime, Utc};
use jid::BareJid;
use std::num::TryFromIntError;
use thiserror::Error;
use waddle_xmpp_core::mam::{ArchiveOrdinal, ArchivedMessage, ArchivedRichMessage};
use waddle_xmpp_core::xep0359::StanzaId;

/// Canonical ingress authority's expectation for this archive projection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArchiveExpectation {
    Fresh,
    Existing {
        stanza_id: StanzaId,
        archived_at: DateTime<Utc>,
        ordinal: Option<ArchiveOrdinal>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MamTxStoreOutcome {
    Inserted {
        stanza_id: StanzaId,
        ordinal: ArchiveOrdinal,
    },
    Existing {
        stanza_id: StanzaId,
        ordinal: ArchiveOrdinal,
    },
    Repaired {
        stanza_id: StanzaId,
        ordinal: ArchiveOrdinal,
    },
    TombstoneHit(StanzaId),
    /// Reserved for bounded archive retention; current MAM retention is unbounded.
    Expired(StanzaId),
}

#[derive(Debug, Error)]
pub enum MamTxEncodingError {
    #[error("failed to encode MAM rich payload")]
    RichPayload(#[source] serde_json::Error),
    #[error("nickname generation does not fit the archive column")]
    NicknameGeneration(#[source] TryFromIntError),
}

#[derive(Debug, Error)]
pub enum MamTxStoreError {
    #[error("MAM archive store requires a caller-owned transaction")]
    TransactionRequired,
    #[error("MAM archive database error: {0}")]
    Database(#[from] MamSqlError),
    #[error("MAM archive encoding error: {0}")]
    Encoding(#[from] MamTxEncodingError),
    #[error("MAM archive row could not be decoded")]
    Decoding(#[from] MamStorageError),
    #[error("MAM archived stanza XML could not be parsed")]
    StanzaXml(#[from] minidom::Error),
    #[error("MAM archive projection conflicts with canonical identity: {}", stanza_id.id)]
    ProjectionConflict { stanza_id: StanzaId },
    #[error("MAM archive id conflicts with canonical identity: {}", stanza_id.id)]
    Conflict { stanza_id: StanzaId },
    #[error("MAM archive ordinal conflicts with canonical identity: {}", stanza_id.id)]
    OrdinalConflict {
        stanza_id: StanzaId,
        ordinal: ArchiveOrdinal,
    },
}

fn require_transaction(in_transaction: bool) -> Result<(), MamTxStoreError> {
    if in_transaction {
        Ok(())
    } else {
        Err(MamTxStoreError::TransactionRequired)
    }
}

fn expected_message(
    archive: &BareJid,
    message: &ArchivedMessage,
    expectation: &ArchiveExpectation,
) -> Result<(ArchivedMessage, StanzaId), MamTxStoreError> {
    let mut message = message.clone();
    let id = match expectation {
        ArchiveExpectation::Fresh => StanzaId::new(
            if message.id.is_empty() {
                uuid::Uuid::now_v7().to_string()
            } else {
                message.id.clone()
            },
            archive.clone().into(),
        ),
        ArchiveExpectation::Existing {
            stanza_id,
            archived_at,
            ..
        } => {
            if stanza_id.by != *archive {
                return Err(MamTxStoreError::Conflict {
                    stanza_id: stanza_id.clone(),
                });
            }
            message.timestamp = *archived_at;
            stanza_id.clone()
        }
    };
    message.id = id.id.clone();
    Ok((message, id))
}

/// Every non-tombstone archive column is immutable. Link-preview enrichment lives
/// outside this row. XML compares as a typed element tree, preserving payloads,
/// child order and text while ignoring serialization-only prefix/attribute order.
/// Timestamp equality is evaluated at each backend's stored precision.
fn same_projection(
    stored: &ArchivedMessage,
    expected: &ArchivedMessage,
    timestamp_matches: bool,
) -> Result<bool, MamTxStoreError> {
    let xml = |message: &ArchivedMessage| {
        message
            .stanza_xml
            .as_deref()
            .map(str::parse::<minidom::Element>)
            .transpose()
    };
    Ok(timestamp_matches
        && stored.from == expected.from
        && stored.to == expected.to
        && stored.body == expected.body
        && stored.stanza_id == expected.stanza_id
        && stored.thread == expected.thread
        && stored.reply == expected.reply
        && stored.origin_id == expected.origin_id
        && stored.message_type == expected.message_type
        && stored.rich == expected.rich
        && stored.nickname_generation == expected.nickname_generation
        && xml(stored)? == xml(expected)?)
}

/// The lookup of the archive row for `stanza_id`.
fn existing_row_query(stanza_id: &StanzaId) -> MamSql {
    let mut existing = MamSql::new(format!(
        "SELECT {SELECT_COLUMNS} FROM main.mam_messages WHERE id = "
    ));
    existing.push_bind(&stanza_id.id);
    existing
}

/// The outcome for a message whose archive row already exists.
fn existing_row_outcome(
    row: &MamRow,
    archive: &BareJid,
    message: &ArchivedMessage,
    expectation: &ArchiveExpectation,
    stanza_id: StanzaId,
) -> Result<MamTxStoreOutcome, MamTxStoreError> {
    // SELECT_COLUMNS order: room_jid is column 1, archive_seq is column 16.
    let recorded_archive = row.get_text(1)?;
    let stored_ordinal = row.get_i64(16)?;
    if matches!(expectation, ArchiveExpectation::Fresh) || recorded_archive != archive.to_string() {
        return Err(MamTxStoreError::Conflict { stanza_id });
    }
    let ordinal = decode_ordinal(stored_ordinal)?;
    if let ArchiveExpectation::Existing {
        ordinal: Some(recorded),
        ..
    } = expectation
    {
        if *recorded != ordinal {
            return Err(MamTxStoreError::OrdinalConflict {
                stanza_id,
                ordinal: *recorded,
            });
        }
    }
    let stored = decode_message_row(row)?;
    if stored
        .rich
        .as_ref()
        .is_some_and(ArchivedRichMessage::is_tombstoned)
    {
        return Ok(MamTxStoreOutcome::TombstoneHit(stanza_id));
    }
    if !same_projection(&stored, message, stored.timestamp == message.timestamp)? {
        return Err(MamTxStoreError::ProjectionConflict { stanza_id });
    }
    Ok(MamTxStoreOutcome::Existing { stanza_id, ordinal })
}

fn origin_tombstone_outcome(id: String, archive: &BareJid) -> MamTxStoreOutcome {
    MamTxStoreOutcome::TombstoneHit(StanzaId::new(id, archive.clone().into()))
}

/// The encoded columns of a row that is about to be inserted.
struct EncodedColumns {
    rich_payload: Option<String>,
    nickname_generation: Option<i64>,
}

fn encode_columns(message: &ArchivedMessage) -> Result<EncodedColumns, MamTxEncodingError> {
    let rich_payload = message
        .rich
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(MamTxEncodingError::RichPayload)?;
    let nickname_generation = message
        .nickname_generation
        .map(i64::try_from)
        .transpose()
        .map_err(MamTxEncodingError::NicknameGeneration)?;
    Ok(EncodedColumns {
        rich_payload,
        nickname_generation,
    })
}

/// The ordinal a repair must keep, when the canonical authority recorded one.
fn recorded_ordinal(expectation: &ArchiveExpectation) -> Option<ArchiveOrdinal> {
    match expectation {
        ArchiveExpectation::Existing {
            ordinal: Some(ordinal),
            ..
        } => Some(*ordinal),
        _ => None,
    }
}

fn message_insert<'a>(
    archive: &'a BareJid,
    message: &'a ArchivedMessage,
    columns: &'a EncodedColumns,
    ordinal: ArchiveOrdinal,
) -> MessageInsert<'a> {
    MessageInsert {
        archive_id: &message.id,
        archive_jid: archive,
        message,
        rich_payload: columns.rich_payload.as_deref(),
        nickname_generation: columns.nickname_generation,
        ordinal,
    }
}

/// A unique violation while repairing at a recorded ordinal means another row
/// holds that position.
fn insert_error(
    error: MamSqlError,
    expectation: &ArchiveExpectation,
    stanza_id: &StanzaId,
    ordinal: ArchiveOrdinal,
) -> MamTxStoreError {
    match expectation {
        ArchiveExpectation::Existing {
            ordinal: Some(_), ..
        } if error.is_unique_violation() => MamTxStoreError::OrdinalConflict {
            stanza_id: stanza_id.clone(),
            ordinal,
        },
        _ => MamTxStoreError::Database(error),
    }
}

/// The outcome of an insert; no stored id means the id was already taken.
fn inserted_outcome(
    stored: Option<String>,
    expectation: ArchiveExpectation,
    stanza_id: StanzaId,
    ordinal: ArchiveOrdinal,
) -> Result<MamTxStoreOutcome, MamTxStoreError> {
    if stored.is_none() {
        return Err(MamTxStoreError::Conflict { stanza_id });
    }
    Ok(match expectation {
        ArchiveExpectation::Fresh => MamTxStoreOutcome::Inserted { stanza_id, ordinal },
        ArchiveExpectation::Existing { .. } => MamTxStoreOutcome::Repaired { stanza_id, ordinal },
    })
}

/// Store using a caller-owned transaction on any [`MamSqlExecutor`]. The
/// caller owns commit and rollback.
/// MAM currently has unbounded retention, so absent recorded identities are repaired.
///
/// [`store_archived_message_sync`] runs the same statements and decisions on a
/// [`MamSqlSyncExecutor`].
pub async fn store_archived_message(
    conn: &mut dyn MamSqlExecutor,
    archive: &BareJid,
    message: &ArchivedMessage,
    expectation: ArchiveExpectation,
) -> Result<MamTxStoreOutcome, MamTxStoreError> {
    require_transaction(conn.in_transaction())?;
    let (message, stanza_id) = expected_message(archive, message, &expectation)?;
    if let Some(row) = existing_row_query(&stanza_id)
        .fetch_optional(&mut *conn)
        .await?
    {
        return existing_row_outcome(&row, archive, &message, &expectation, stanza_id);
    }
    if let Some(id) = find_origin_tombstone_sqlite(conn, archive, &message).await? {
        return Ok(origin_tombstone_outcome(id, archive));
    }
    let columns = encode_columns(&message)?;
    let ordinal = match recorded_ordinal(&expectation) {
        Some(ordinal) => {
            preserve_sqlite(conn, archive, ordinal).await?;
            ordinal
        }
        None => allocate_sqlite(conn, archive).await?,
    };
    let stored = insert_sqlite_message_on_connection(
        conn,
        message_insert(archive, &message, &columns, ordinal),
        InsertConflict::DoNothing,
    )
    .await
    .map_err(|error| insert_error(error, &expectation, &stanza_id, ordinal))?;
    inserted_outcome(stored, expectation, stanza_id, ordinal)
}

/// [`store_archived_message`] for code that already holds the writer thread,
/// such as a `Database::write` closure: the same statements in the same order
/// and the same outcomes, without an await.
pub fn store_archived_message_sync(
    conn: &mut dyn MamSqlSyncExecutor,
    archive: &BareJid,
    message: &ArchivedMessage,
    expectation: ArchiveExpectation,
) -> Result<MamTxStoreOutcome, MamTxStoreError> {
    require_transaction(conn.in_transaction())?;
    let (message, stanza_id) = expected_message(archive, message, &expectation)?;
    if let Some(row) = existing_row_query(&stanza_id).fetch_optional_sync(&mut *conn)? {
        return existing_row_outcome(&row, archive, &message, &expectation, stanza_id);
    }
    if let Some(id) = find_origin_tombstone_sqlite_sync(conn, archive, &message)? {
        return Ok(origin_tombstone_outcome(id, archive));
    }
    let columns = encode_columns(&message)?;
    let ordinal = match recorded_ordinal(&expectation) {
        Some(ordinal) => {
            preserve_sqlite_sync(conn, archive, ordinal)?;
            ordinal
        }
        None => allocate_sqlite_sync(conn, archive)?,
    };
    let stored = insert_sqlite_message_do_nothing_sync(
        conn,
        message_insert(archive, &message, &columns, ordinal),
    )
    .map_err(|error| insert_error(error, &expectation, &stanza_id, ordinal))?;
    inserted_outcome(stored, expectation, stanza_id, ordinal)
}

#[cfg(test)]
mod tests {
    use super::store_archived_message;
    use super::{ArchiveExpectation, MamTxStoreError, MamTxStoreOutcome};
    use crate::mam::storage::{MamStorage, TenantMamStorage};
    use chrono::{Duration, Utc};
    use waddle_tenancy::tenant_db::TxMode;
    use waddle_xmpp_core::mam::ArchiveOrdinal;
    use waddle_xmpp_core::mam::{
        ArchivedMessage, ArchivedMucSender, ArchivedRichMessage, ArchivedTombstone,
    };
    use waddle_xmpp_core::types::{Affiliation, Role};
    use waddle_xmpp_core::xep0359::{OriginId, StanzaId};
    use xmpp_parsers::message::MessageType;
    fn fixture(archive: &jid::BareJid, id: &str, origin_id: Option<&str>) -> ArchivedMessage {
        ArchivedMessage {
            id: id.to_string(),
            body: Some("transactional MAM archive fixture".to_string()),
            origin_id: origin_id.map(OriginId::new),
            message_type: MessageType::Groupchat,
            rich: Some(ArchivedRichMessage {
                muc_sender: Some(ArchivedMucSender {
                    jid: "alice@example.com/session-a"
                        .parse()
                        .expect("valid test sender JID"),
                    affiliation: Affiliation::Member,
                    role: Role::Participant,
                }),
                ..ArchivedRichMessage::default()
            }),
            ..ArchivedMessage::for_test(
                format!("{archive}/alice")
                    .parse()
                    .expect("valid test occupant JID"),
                jid::Jid::from(archive.clone()),
            )
        }
    }

    fn unique_archive() -> jid::BareJid {
        format!("lane-a-{}@conference.example.com", uuid::Uuid::now_v7())
            .parse()
            .expect("valid test archive JID")
    }

    /// Archive ids are the GLOBAL `mam_messages` primary key and the test
    /// database persists across runs, so every fixture id must be minted
    /// per run — a constant id collides with a committed row from an
    /// earlier invocation and turns the insert into a `Conflict`.
    fn unique_id(prefix: &str) -> String {
        format!("{prefix}-{}", uuid::Uuid::now_v7())
    }

    #[tokio::test]
    async fn sqlite_tx_write_preserves_canonical_identity_and_repairs_recorded_timestamp() {
        let storage = TenantMamStorage::open_for_test().await.expect("MAM schema");
        let db = storage.tenant_db().clone();
        let archive = unique_archive();
        let mut message = fixture(&archive, &unique_id("canonical"), Some("origin"));
        let wire_id = unique_id("wire");
        message.stanza_id = Some(StanzaId::new(wire_id.clone(), archive.clone().into()));
        message.stanza_xml = None;
        let mut tx = db.begin(TxMode::Write).await.expect("begin");
        assert!(matches!(
            store_archived_message(&mut tx, &archive, &message, ArchiveExpectation::Fresh)
                .await
                .expect("insert"),
            MamTxStoreOutcome::Inserted { .. }
        ));
        assert!(matches!(
            store_archived_message(&mut tx, &archive, &message, ArchiveExpectation::Fresh).await,
            Err(MamTxStoreError::Conflict { .. })
        ));
        tx.rollback().await.expect("rollback");
        let archived_at = Utc::now() - Duration::days(365);
        let id = StanzaId::new(message.id.clone(), archive.clone().into());
        let expected = ArchiveExpectation::Existing {
            stanza_id: id.clone(),
            archived_at,
            ordinal: None,
        };
        let mut tx = db.begin(TxMode::Write).await.expect("begin repair");
        assert_eq!(
            store_archived_message(&mut tx, &archive, &message, expected.clone())
                .await
                .expect("repair"),
            MamTxStoreOutcome::Repaired {
                stanza_id: id.clone(),
                ordinal: ArchiveOrdinal::from_storage(1).expect("positive ordinal")
            }
        );
        assert_eq!(
            store_archived_message(&mut tx, &archive, &message, expected.clone())
                .await
                .expect("existing"),
            MamTxStoreOutcome::Existing {
                stanza_id: id.clone(),
                ordinal: ArchiveOrdinal::from_storage(1).expect("positive ordinal")
            }
        );
        let another = fixture(&archive, &unique_id("same-origin"), Some("origin"));
        assert!(matches!(
            store_archived_message(&mut tx, &archive, &another, ArchiveExpectation::Fresh)
                .await
                .expect("origin id does not deduplicate"),
            MamTxStoreOutcome::Inserted { .. }
        ));
        tx.commit().await.expect("commit repair");
        let stored = storage
            .get_message(&message.id)
            .await
            .expect("get")
            .expect("row");
        assert_eq!(
            stored.timestamp.timestamp_millis(),
            archived_at.timestamp_millis()
        );
        assert_eq!(stored.stanza_id, message.stanza_id);
        assert_eq!(
            waddle_xmpp_core::mam::archived_inner_message(&stored).attr("id"),
            Some(wire_id.as_str())
        );
        storage
            .replace_with_tombstone(
                &message.id,
                ArchivedTombstone {
                    retraction_id: None,
                    stamp: Utc::now(),
                    moderation: None,
                    reason: None,
                    replaces_id: None,
                    sender_scope: None,
                },
            )
            .await
            .expect("tombstone");
        let mut tx = db.begin(TxMode::Write).await.expect("begin tombstone");
        assert_eq!(
            store_archived_message(&mut tx, &archive, &message, expected)
                .await
                .expect("tombstone hit"),
            MamTxStoreOutcome::TombstoneHit(id)
        );
        assert!(matches!(
            store_archived_message(&mut tx, &archive, &message, ArchiveExpectation::Fresh).await,
            Err(MamTxStoreError::Conflict { .. })
        ));
        let retry = fixture(&archive, &unique_id("retry"), Some("origin"));
        assert!(matches!(
            store_archived_message(&mut tx, &archive, &retry, ArchiveExpectation::Fresh)
                .await
                .expect("origin tombstone"),
            MamTxStoreOutcome::TombstoneHit(_)
        ));
        tx.rollback().await.expect("rollback");
    }
}
