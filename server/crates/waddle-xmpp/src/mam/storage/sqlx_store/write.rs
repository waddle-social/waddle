use super::allocation::allocate_sqlite;
use super::decode::{
    decode_message_row, decode_rich_payload, encode_nickname_generation, encode_rich_payload,
};
use super::schema::SELECT_COLUMNS;
use crate::mam::storage::tombstone::origin_id_tombstone_match;
use crate::mam::storage::{
    MamSql, MamSqlError, MamSqlExecutor, MamStorageError, StoreOutcome, TerminalTombstoneOutcome,
};
use crate::muc::RoomClaimFenceContext;
use jid::BareJid;
use sqlx::{SqliteConnection, SqlitePool};
use tracing::debug;
use uuid::Uuid;
use waddle_xmpp_core::mam::{
    ArchiveOrdinal, ArchivedMessage, ArchivedRichMessage, ArchivedRichPayload, CorrectionScope,
};

pub(super) async fn store_message(
    pool: &SqlitePool,
    archive_jid: &BareJid,
    message: &ArchivedMessage,
) -> Result<StoreOutcome, MamStorageError> {
    // Acquire the write reservation before tombstone reads: a deferred
    // WAL transaction cannot upgrade a snapshot after another writer commits.
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let outcome = store_message_sqlite_connection(&mut *tx, archive_jid, message).await?;
    if matches!(&outcome, StoreOutcome::TombstoneHit(_)) {
        tx.rollback().await?;
    } else {
        tx.commit().await?;
    }
    Ok(outcome)
}

impl super::SqlxMamStorage {
    /// Store a message in a caller-owned SQLite transaction.
    pub async fn store_message_on_sqlite_connection(
        conn: &mut SqliteConnection,
        archive: &BareJid,
        message: &ArchivedMessage,
    ) -> Result<StoreOutcome, MamStorageError> {
        store_message_sqlite_connection(conn, archive, message).await
    }

    /// SQLite has no cluster claim relation, matching the pool-backed
    /// implementation's portable fallback to ordinary archive storage.
    pub async fn store_message_fenced_on_sqlite_connection(
        conn: &mut SqliteConnection,
        archive: &BareJid,
        message: &ArchivedMessage,
        fence: &RoomClaimFenceContext,
    ) -> Result<StoreOutcome, MamStorageError> {
        let _ = fence;
        store_message_sqlite_connection(conn, archive, message).await
    }
}

pub(super) async fn store_message_sqlite_connection(
    conn: &mut dyn MamSqlExecutor,
    archive_jid: &BareJid,
    message: &ArchivedMessage,
) -> Result<StoreOutcome, MamStorageError> {
    require_transaction(conn.in_transaction())?;
    let rich_payload = encode_rich_payload(message)?;
    let nickname_generation = encode_nickname_generation(message.nickname_generation)?;
    let archive_id = if message.id.is_empty() {
        Uuid::now_v7().to_string()
    } else {
        message.id.clone()
    };
    if let Some(id) = find_origin_tombstone_sqlite(conn, archive_jid, message).await? {
        return Ok(StoreOutcome::TombstoneHit(id));
    }
    let ordinal = allocate_sqlite(conn, archive_jid).await?;
    insert_sqlite_message_on_connection(
        conn,
        MessageInsert {
            archive_id: &archive_id,
            archive_jid,
            message,
            rich_payload: rich_payload.as_deref(),
            nickname_generation,
            ordinal,
        },
        InsertConflict::Error,
    )
    .await?;
    Ok(StoreOutcome::Stored {
        stanza_id: archive_id,
        ordinal,
    })
}

fn require_transaction(in_transaction: bool) -> Result<(), MamStorageError> {
    if in_transaction {
        Ok(())
    } else {
        Err(MamStorageError::Database(
            "MAM write requires a caller-owned transaction".to_owned(),
        ))
    }
}

pub(super) enum InsertConflict {
    Error,
    DoNothing,
}

pub(super) struct MessageInsert<'a> {
    pub archive_id: &'a str,
    pub archive_jid: &'a BareJid,
    pub message: &'a ArchivedMessage,
    pub rich_payload: Option<&'a str>,
    pub nickname_generation: Option<i64>,
    pub ordinal: ArchiveOrdinal,
}

pub(super) async fn insert_sqlite_message_on_connection(
    conn: &mut dyn MamSqlExecutor,
    insert: MessageInsert<'_>,
    conflict: InsertConflict,
) -> Result<Option<String>, MamSqlError> {
    let archive_jid_str = insert.archive_jid.to_string();
    let from_jid_str = insert.message.from.to_string();
    let to_jid_str = insert.message.to.to_string();
    let reply_to_id = insert.message.reply.as_ref().map(|reply| reply.id.as_str());
    let reply_to_jid = insert
        .message
        .reply
        .as_ref()
        .and_then(|reply| reply.to.as_ref())
        .map(jid::Jid::to_string);
    let message_type = waddle_xmpp_core::mam::message_type_wire_str(&insert.message.message_type);

    let mut query = MamSql::new(
        "INSERT INTO main.mam_messages (id, room_jid, timestamp, from_jid, to_jid, body, stanza_id, thread_id, reply_to_id, reply_to_jid, origin_id, message_type, stanza_xml, rich_payload, nickname_generation, parent_thread_id, archive_seq) VALUES (",
    );
    query
        .push_bind(insert.archive_id)
        .push(", ")
        .push_bind(archive_jid_str.as_str())
        .push(", ")
        .push_bind(insert.message.timestamp.to_rfc3339())
        .push(", ")
        .push_bind(from_jid_str.as_str())
        .push(", ")
        .push_bind(to_jid_str.as_str())
        .push(", ")
        .push_bind(insert.message.body.as_deref())
        .push(", ")
        .push_bind(
            insert
                .message
                .stanza_id
                .as_ref()
                .map(|stanza_id| stanza_id.id.as_str()),
        )
        .push(", ")
        .push_bind(
            insert
                .message
                .thread
                .as_ref()
                .map(|thread| thread.id.as_str()),
        )
        .push(", ")
        .push_bind(reply_to_id)
        .push(", ")
        .push_bind(reply_to_jid.as_deref())
        .push(", ")
        .push_bind(
            insert
                .message
                .origin_id
                .as_ref()
                .map(|origin_id| origin_id.id.as_str()),
        )
        .push(", ")
        .push_bind(message_type)
        .push(", ")
        .push_bind(insert.message.stanza_xml.as_deref())
        .push(", ")
        .push_bind(insert.rich_payload)
        .push(", ")
        .push_bind(insert.nickname_generation)
        .push(", ")
        .push_bind(
            insert
                .message
                .thread
                .as_ref()
                .and_then(|thread| thread.parent.as_ref())
                .map(|parent| parent.as_str()),
        )
        .push(", ")
        .push_bind(insert.ordinal.to_storage())
        .push(")");

    match conflict {
        InsertConflict::Error => {
            query.execute(conn).await?;
            Ok(Some(insert.archive_id.to_string()))
        }
        InsertConflict::DoNothing => {
            query.push(" ON CONFLICT (id) DO NOTHING RETURNING id");
            query
                .fetch_optional(conn)
                .await?
                .map(|row| row.get_text(0))
                .transpose()
        }
    }
}

pub(super) async fn find_origin_tombstone_sqlite(
    conn: &mut dyn MamSqlExecutor,
    archive: &BareJid,
    message: &ArchivedMessage,
) -> Result<Option<String>, MamSqlError> {
    let Some(origin) = message.origin_id.as_ref() else {
        return Ok(None);
    };
    let mut query = MamSql::new("SELECT ");
    query
        .push(SELECT_COLUMNS)
        .push(" FROM main.mam_messages WHERE room_jid = ")
        .push_bind(archive.to_string())
        .push(" AND origin_id = ")
        .push_bind(origin.as_str())
        .push(" ORDER BY archive_seq ASC");
    for row in query.fetch_all(conn).await? {
        let candidate = decode_message_row(&row).map_err(|error| MamSqlError::new(error, false))?;
        if origin_id_tombstone_match(&candidate, message) {
            return Ok(Some(candidate.id));
        }
    }
    Ok(None)
}

pub(super) async fn replace_with_tombstone(
    pool: &SqlitePool,
    archive_id: &str,
    tombstone: waddle_xmpp_core::mam::ArchivedTombstone,
) -> Result<bool, MamStorageError> {
    // The original and each of its XEP-0308 corrections change together.
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let replaced =
        replace_with_tombstone_sqlite_connection(&mut *tx, archive_id, tombstone).await?;
    tx.commit().await?;
    Ok(replaced)
}

pub(super) async fn replace_with_terminal_tombstone(
    pool: &SqlitePool,
    archive_id: &str,
    tombstone: waddle_xmpp_core::mam::ArchivedTombstone,
) -> Result<TerminalTombstoneOutcome, MamStorageError> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let outcome =
        replace_with_terminal_tombstone_sqlite_connection(&mut *tx, archive_id, tombstone).await?;
    tx.commit().await?;
    Ok(outcome)
}

impl super::SqlxMamStorage {
    pub async fn replace_with_tombstone_on_sqlite_connection(
        conn: &mut SqliteConnection,
        archive_id: &str,
        tombstone: waddle_xmpp_core::mam::ArchivedTombstone,
    ) -> Result<bool, MamStorageError> {
        replace_with_tombstone_sqlite_connection(conn, archive_id, tombstone).await
    }

    pub async fn replace_with_terminal_tombstone_on_sqlite_connection(
        conn: &mut SqliteConnection,
        archive_id: &str,
        tombstone: waddle_xmpp_core::mam::ArchivedTombstone,
    ) -> Result<TerminalTombstoneOutcome, MamStorageError> {
        replace_with_terminal_tombstone_sqlite_connection(conn, archive_id, tombstone).await
    }
}

pub(super) async fn replace_with_tombstone_sqlite_connection(
    conn: &mut dyn MamSqlExecutor,
    archive_id: &str,
    tombstone: waddle_xmpp_core::mam::ArchivedTombstone,
) -> Result<bool, MamStorageError> {
    let mut current = MamSql::new("SELECT rich_payload FROM main.mam_messages WHERE id = ");
    current.push_bind(archive_id);
    let current_rich_payload = current
        .fetch_optional(&mut *conn)
        .await?
        .map(|row| row.get_opt_text(0))
        .transpose()?
        .flatten();
    let encoded = encode_tombstone_payload(
        tombstone.clone(),
        occupant_id_of(current_rich_payload.as_deref())?,
    )?;
    let mut builder = MamSql::new(
        "UPDATE main.mam_messages SET body = NULL, stanza_xml = NULL, thread_id = NULL, parent_thread_id = NULL, reply_to_id = NULL, reply_to_jid = NULL, rich_payload = ",
    );
    builder
        .push_bind(encoded.as_str())
        .push(" WHERE id = ")
        .push_bind(archive_id);
    let rows = builder.execute(&mut *conn).await?;
    debug!(archive_id = %archive_id, rows_affected = rows, "Replaced archived message with tombstone");
    if rows > 0 {
        tombstone_corrections_sqlite(conn, archive_id, &tombstone).await?;
    }
    Ok(rows > 0)
}

pub(super) async fn replace_with_terminal_tombstone_sqlite_connection(
    conn: &mut dyn MamSqlExecutor,
    archive_id: &str,
    tombstone: waddle_xmpp_core::mam::ArchivedTombstone,
) -> Result<TerminalTombstoneOutcome, MamStorageError> {
    loop {
        let mut query = MamSql::new("SELECT rich_payload FROM main.mam_messages WHERE id = ");
        query.push_bind(archive_id);
        let current_rich_payload = query
            .fetch_optional(&mut *conn)
            .await?
            .map(|row| row.get_opt_text(0))
            .transpose()?;
        let Some(current_rich_payload) = current_rich_payload else {
            return Ok(TerminalTombstoneOutcome::NotFound);
        };
        let current_rich = decode_rich_payload(current_rich_payload.as_deref())?;
        if current_rich
            .as_ref()
            .is_some_and(ArchivedRichMessage::is_tombstoned)
        {
            return Ok(TerminalTombstoneOutcome::AlreadyTombstoned);
        }
        let encoded = encode_tombstone_payload(
            tombstone.clone(),
            current_rich
                .as_ref()
                .and_then(|rich| rich.occupant_id.clone()),
        )?;

        let mut update = MamSql::new(
            "UPDATE main.mam_messages SET body = NULL, stanza_xml = NULL, thread_id = NULL, parent_thread_id = NULL, reply_to_id = NULL, reply_to_jid = NULL, rich_payload = ",
        );
        update
            .push_bind(encoded.as_str())
            .push(" WHERE id = ")
            .push_bind(archive_id)
            .push(" AND rich_payload IS ")
            .push_bind(current_rich_payload.as_deref());
        if update.execute(&mut *conn).await? > 0 {
            debug!(archive_id = %archive_id, "Replaced live archived message with terminal tombstone");
            tombstone_corrections_sqlite(conn, archive_id, &tombstone).await?;
            return Ok(TerminalTombstoneOutcome::Replaced);
        }
    }
}

/// XEP-0424 §Tombstones: a retraction applies to a message together with all
/// of its XEP-0308 corrections, and the archive replaces each correction with
/// a tombstone that keeps its `<replace/>`. Corrections reference the original
/// by the `<replace id/>` value: its wire id or, for 1:1 clients, its
/// origin-id. Only corrections by the original's author are affected; live
/// corrections only (an existing tombstone stays terminal).
const CORRECTION_TOMBSTONE_SET: &str = "SET body = NULL, stanza_xml = NULL, thread_id = NULL, parent_thread_id = NULL, reply_to_id = NULL, reply_to_jid = NULL, rich_payload = ";

/// `(room_jid, from_jid, message_type, stanza_id, origin_id)` of the retracted row.
type CorrectionOriginRow = (String, String, String, Option<String>, Option<String>);

/// Append the candidate filter: rows of the original's archive, other than the
/// original, whose payload may be a correction naming one of the original's
/// ids. `LIKE` only prefilters; the payload is decoded and compared as typed
/// data afterwards.
fn push_correction_candidates(
    query: &mut MamSql,
    archive: String,
    original_archive_id: String,
    scope: &CorrectionScope,
) {
    query
        .push_bind(archive)
        .push(" AND id <> ")
        .push_bind(original_archive_id)
        .push(" AND (");
    for (index, id) in scope.reference_ids().iter().enumerate() {
        if index > 0 {
            query.push(" OR ");
        }
        query
            .push("rich_payload LIKE ")
            .push_bind(waddle_xmpp_core::mam::correction_payload_like_pattern(id))
            .push(" ESCAPE '\\'");
    }
    query.push(") ORDER BY archive_seq ASC");
}

fn correction_scope(original: CorrectionOriginRow) -> Option<(String, CorrectionScope)> {
    let (archive, author, message_type, wire_id, origin_id) = original;
    CorrectionScope::new(
        &author,
        message_type == "groupchat",
        wire_id.as_deref(),
        origin_id.as_deref(),
    )
    .map(|scope| (archive, scope))
}

/// Decode candidate rows and encode the tombstone payload for each live
/// correction of the original, as `(row id, encoded payload)`.
fn correction_updates(
    scope: &CorrectionScope,
    rows: Vec<(String, String, Option<String>)>,
    tombstone: &waddle_xmpp_core::mam::ArchivedTombstone,
) -> Result<Vec<(String, String)>, MamStorageError> {
    let decoded = rows
        .into_iter()
        .map(|(id, from, payload)| Ok((id, from, decode_rich_payload(payload.as_deref())?)))
        .collect::<Result<Vec<_>, MamStorageError>>()?;
    scope
        .replacements(
            decoded
                .iter()
                .map(|(id, from, rich)| (id.clone(), from.clone(), rich.as_ref())),
            tombstone,
        )
        .into_iter()
        .map(|(id, replacement)| {
            let occupant_id = decoded
                .iter()
                .find(|(candidate, _, _)| *candidate == id)
                .and_then(|(_, _, rich)| rich.as_ref())
                .and_then(|rich| rich.occupant_id.clone());
            Ok((id, encode_tombstone_payload(replacement, occupant_id)?))
        })
        .collect()
}

async fn tombstone_corrections_sqlite(
    conn: &mut dyn MamSqlExecutor,
    original_archive_id: &str,
    tombstone: &waddle_xmpp_core::mam::ArchivedTombstone,
) -> Result<(), MamStorageError> {
    let mut original_query = MamSql::new(
        "SELECT room_jid, from_jid, message_type, stanza_id, origin_id FROM main.mam_messages WHERE id = ",
    );
    original_query.push_bind(original_archive_id);
    let original: Option<CorrectionOriginRow> = original_query
        .fetch_optional(&mut *conn)
        .await?
        .map(|row| {
            Ok::<_, MamSqlError>((
                row.get_text(0)?,
                row.get_text(1)?,
                row.get_text(2)?,
                row.get_opt_text(3)?,
                row.get_opt_text(4)?,
            ))
        })
        .transpose()?;
    let Some((archive, scope)) = original.and_then(correction_scope) else {
        return Ok(());
    };
    let mut query =
        MamSql::new("SELECT id, from_jid, rich_payload FROM main.mam_messages WHERE room_jid = ");
    push_correction_candidates(&mut query, archive, original_archive_id.to_owned(), &scope);
    let rows = query
        .fetch_all(&mut *conn)
        .await?
        .into_iter()
        .map(|row| Ok::<_, MamSqlError>((row.get_text(0)?, row.get_text(1)?, row.get_opt_text(2)?)))
        .collect::<Result<Vec<_>, _>>()?;
    for (id, encoded) in correction_updates(&scope, rows, tombstone)? {
        let mut update = MamSql::new(format!(
            "UPDATE main.mam_messages {CORRECTION_TOMBSTONE_SET}"
        ));
        update
            .push_bind(encoded)
            .push(" WHERE id = ")
            .push_bind(id.as_str());
        update.execute(&mut *conn).await?;
        debug!(archive_id = %id, "Replaced archived correction with tombstone");
    }
    Ok(())
}

/// The XEP-0421 occupant-id of an archived row's rich payload, kept on its
/// tombstone.
fn occupant_id_of(
    rich_payload: Option<&str>,
) -> Result<Option<waddle_xmpp_core::mam::ArchivedOccupantId>, MamStorageError> {
    Ok(decode_rich_payload(rich_payload)?.and_then(|rich| rich.occupant_id))
}

fn encode_tombstone_payload(
    tombstone: waddle_xmpp_core::mam::ArchivedTombstone,
    occupant_id: Option<waddle_xmpp_core::mam::ArchivedOccupantId>,
) -> Result<String, MamStorageError> {
    let payload = ArchivedRichMessage {
        payload: Some(ArchivedRichPayload::Tombstone(tombstone)),
        reply: None,
        references: Vec::new(),
        mentions: Vec::new(),
        subjects: Default::default(),
        // XEP-0421 §Business Rules: the occupant-id MUST be attached to
        // every groupchat message the MUC sends, including archived ones,
        // and the XEP-0425 tombstone example keeps it. XEP-0424
        // §Tombstones only replaces the body and leak-prone elements.
        occupant_id,
        // The real-JID item identifies the original sender and does not
        // survive the tombstone replacement.
        muc_sender: None,
    };
    serde_json::to_string(&payload)
        .map_err(|error| MamStorageError::Serialization(error.to_string()))
}
