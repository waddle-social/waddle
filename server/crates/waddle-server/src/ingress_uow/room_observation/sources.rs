use crate::db::Rows;
use crate::ingress_uow::DbRetryClass;
use chrono::{DateTime, Utc};
use jid::BareJid;
use sha2::{Digest, Sha256};
use uuid::Uuid;
use waddle_extensions::{
    MessageRevision, ObservationGeneration, OriginId, PluginId, RoomMessageSource,
    RoomObservationScope, RoomObservationSubscription, Sha256Digest, StanzaId, Timestamp,
};
use waddle_xmpp::ingress::{IngressEffectIntent, IngressEffectKey, IngressEffectKind, MessageKey};
use waddle_xmpp::xep::xep0308;
use waddle_xmpp_core::xep0359;
use xmpp_parsers::message::Message;

use crate::db::{Row, Value};
use crate::ingress_substrate::EffectReceiptKind;
use crate::ingress_uow::IngressUowTransaction;

use super::observation_body::observation_body;
use super::{CapturedRoomSource, ObservationError};

pub(super) struct StoredSource {
    pub key: MessageKey,
    pub source: RoomMessageSource,
    pub retracted: bool,
}

pub(super) fn canonical_scope(scope: &RoomObservationScope) -> RoomObservationScope {
    match scope {
        RoomObservationScope::AllHostedRooms => RoomObservationScope::AllHostedRooms,
        RoomObservationScope::Rooms(rooms) => {
            let mut rooms = rooms.clone();
            rooms.sort_by_key(ToString::to_string);
            rooms.dedup();
            RoomObservationScope::Rooms(rooms)
        }
        _ => scope.clone(),
    }
}

pub(super) const WORK_KEYS_FOR_SOURCE_SQL: &str =
    "SELECT message_key FROM extension_room_observation_work WHERE source_key = ?";

pub(super) const ROOTS_FOR_TARGET_SQL: &str = "SELECT source_key FROM extension_room_sources WHERE room_jid = ? AND (root_stanza_id = ? OR revision_stanza_id = ?) UNION SELECT source_key FROM extension_room_source_revisions WHERE room_jid = ? AND room_stanza_id = ?";

/// The message keys in the first column of `rows`.
pub(super) fn message_keys(mut rows: Rows) -> Result<Vec<MessageKey>, ObservationError> {
    let mut keys = Vec::new();
    while let Some(row) = rows.next_row() {
        let key: String = row.get(0)?;
        keys.push(MessageKey::from_storage(
            Uuid::parse_str(&key).map_err(|_| ObservationError::Codec)?,
        ));
    }
    Ok(keys)
}

pub(super) fn root_work_params(root: MessageKey) -> Vec<Value> {
    crate::db_params![root.to_storage().to_string()]
}

/// The canonical parents to lock for `roots`: `additional`, the roots, and the
/// keys of the work each root already holds, in storage order.
pub(super) fn canonical_lock_set(
    additional: &[MessageKey],
    roots: &[MessageKey],
    work_keys: Vec<MessageKey>,
) -> Vec<MessageKey> {
    let mut keys = additional.to_vec();
    keys.extend_from_slice(roots);
    keys.extend(work_keys);
    keys.sort_by_key(MessageKey::to_storage);
    keys.dedup();
    keys
}

/// The root of a locked source must itself be locked.
pub(super) fn require_root_locked(
    root: MessageKey,
    locked: &[MessageKey],
) -> Result<(), ObservationError> {
    if locked.contains(&root) {
        Ok(())
    } else {
        Err(ObservationError::RetryableDatabase(
            DbRetryClass::CanonicalLockContention,
        ))
    }
}

/// Every work item of the locked source must have its canonical row locked.
pub(super) fn require_work_locked(
    work_keys: &[MessageKey],
    locked: &[MessageKey],
) -> Result<(), ObservationError> {
    if work_keys.iter().all(|key| locked.contains(key)) {
        Ok(())
    } else {
        Err(ObservationError::RetryableDatabase(
            DbRetryClass::CanonicalLockContention,
        ))
    }
}

pub(super) fn roots_for_target_params(room: &BareJid, stanza_id: &str) -> Vec<Value> {
    crate::db_params![
        room.to_string(),
        stanza_id,
        stanza_id,
        room.to_string(),
        stanza_id
    ]
}

/// The publications `rows` returned, and the time they settle at.
pub(super) fn publications_to_settle(
    mut rows: Rows,
    now_ms: i64,
) -> Result<(Vec<Uuid>, DateTime<Utc>), ObservationError> {
    let mut ids = Vec::new();
    while let Some(row) = rows.next_row() {
        let id: String = row.get(0)?;
        ids.push(Uuid::parse_str(&id).map_err(|_| ObservationError::Codec)?);
    }
    let now = DateTime::from_timestamp_millis(now_ms).ok_or(ObservationError::Codec)?;
    Ok((ids, now))
}

// The observer is the one of the tenant that runs the room: its MUC service
// is the room's domain.
pub(super) const ACTIVE_SUBSCRIPTION_SQL: &str = "SELECT generation, identity, scope_json FROM extension_room_observers WHERE muc_domain = ? AND plugin_id = ?";

pub(super) fn active_subscription_params(subscription: &RoomObservationSubscription) -> Vec<Value> {
    crate::db_params![
        subscription.room.domain().as_str(),
        subscription.plugin.as_str()
    ]
}

/// Whether the stored observer row, if any, is the subscription's current
/// generation and scope.
pub(super) fn subscription_is_active(
    row: Option<&Row>,
    subscription: &RoomObservationSubscription,
) -> Result<bool, ObservationError> {
    let Some(row) = row else {
        return Ok(false);
    };
    let generation: i64 = row.get(0)?;
    let identity: String = row.get(1)?;
    let scope_json: String = row.get(2)?;
    let scope: RoomObservationScope = serde_json::from_str(&scope_json)?;
    Ok(
        u64::try_from(generation).ok() == Some(subscription.generation.get())
            && identity == subscription.identity.as_str()
            && scope.includes(&subscription.room),
    )
}

pub(super) async fn active_subscription(
    tx: &mut IngressUowTransaction<'_>,
    subscription: &RoomObservationSubscription,
) -> Result<bool, ObservationError> {
    let mut rows = tx
        .transaction_mut()
        .query(
            ACTIVE_SUBSCRIPTION_SQL,
            active_subscription_params(subscription),
        )
        .await?;
    subscription_is_active(rows.next().await?.as_ref(), subscription)
}

pub(super) fn decode_source(row: &Row) -> Result<StoredSource, ObservationError> {
    let key: String = row.get(0)?;
    let source_json: String = row.get(1)?;
    let retracted: i64 = row.get(2)?;
    Ok(StoredSource {
        key: MessageKey::from_storage(Uuid::parse_str(&key).map_err(|_| ObservationError::Codec)?),
        source: serde_json::from_str(&source_json)?,
        retracted: retracted != 0,
    })
}

pub(super) const LOAD_SOURCE_SQL: &str =
    "SELECT source_key, source_json, retracted FROM extension_room_sources WHERE source_key = ?";

pub(super) fn source_key_params(key: MessageKey) -> Vec<Value> {
    crate::db_params![key.to_storage().to_string()]
}

pub(super) const SOURCE_FOR_TARGET_SQL: &str = "SELECT source_key FROM extension_room_source_revisions WHERE room_jid = ? AND room_stanza_id = ?";

/// Only the room's own stanza ids identify an authoritative target.
pub(super) fn is_room_target(room: &BareJid, target: &xep0359::StanzaId) -> bool {
    target.by == *room
}

pub(super) fn revision_lookup_params(room: &BareJid, stanza_id: &str) -> Vec<Value> {
    crate::db_params![room.to_string(), stanza_id]
}

/// The source key of the stored revision mapping row, if any.
pub(super) fn mapped_source_key(row: Option<Row>) -> Result<Option<MessageKey>, ObservationError> {
    let Some(row) = row else {
        return Ok(None);
    };
    let key: String = row.get(0)?;
    Ok(Some(MessageKey::from_storage(
        Uuid::parse_str(&key).map_err(|_| ObservationError::Codec)?,
    )))
}

/// A correction may only revise a source its own sender captured.
pub(super) fn sent_by(stored: StoredSource, sender: &BareJid) -> Option<StoredSource> {
    (&stored.source.sender == sender).then_some(stored)
}

pub(super) const RECORD_REVISION_SQL: &str = "INSERT INTO extension_room_source_revisions (room_jid, room_stanza_id, source_key) VALUES (?, ?, ?) ON CONFLICT (room_jid, room_stanza_id) DO NOTHING";

pub(super) fn record_revision_params(
    room: &BareJid,
    stanza_id: &StanzaId,
    source_key: MessageKey,
) -> Vec<Value> {
    crate::db_params![
        room.to_string(),
        stanza_id.as_str(),
        source_key.to_storage().to_string()
    ]
}

/// The mapping row stored for the revision must name the source being recorded.
pub(super) fn require_mapped_to(
    row: Option<Row>,
    source_key: MessageKey,
) -> Result<(), ObservationError> {
    let stored: String = row.ok_or(ObservationError::Database)?.get(0)?;
    if stored == source_key.to_storage().to_string() {
        Ok(())
    } else {
        Err(ObservationError::SourceConflict)
    }
}

/// The exact semantic receipt identity used by ingress::receipt_key for a
/// frozen RoomObserver intent. The sender/requester fields are not part of
/// that identity; the generation and artifact digest are.
pub(super) fn terminal_identity(
    subscription: &RoomObservationSubscription,
) -> (EffectReceiptKind, [u8; 32]) {
    let semantic_key = IngressEffectKey::RoomObserver(
        subscription.room.clone(),
        subscription.plugin.clone(),
        subscription.generation,
        subscription.identity.clone(),
    );
    (
        EffectReceiptKind::from_storage(IngressEffectKind::RoomObserver.storage_tag()),
        Sha256::digest(semantic_key.storage_identity().as_bytes()).into(),
    )
}

pub(super) const TERMINAL_RECEIPT_SQL: &str = "INSERT INTO extension_room_observation_receipts (plugin_id, generation, room_jid, message_key, category, recorded_at_ms) VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT (plugin_id, generation, room_jid, message_key) DO NOTHING";

pub(super) fn terminal_receipt_params(
    subscription: &RoomObservationSubscription,
    key: MessageKey,
    category: &'static str,
    now_ms: i64,
) -> Result<Vec<Value>, ObservationError> {
    Ok(crate::db_params![
        subscription.plugin.as_str(),
        i64::try_from(subscription.generation.get())
            .map_err(|_| ObservationError::GenerationOutOfRange)?,
        subscription.room.to_string(),
        key.to_storage().to_string(),
        category,
        now_ms
    ])
}

pub(super) const PENDING_WORK_SQL: &str = "SELECT plugin_id, generation, identity, room_jid, message_key FROM extension_room_observation_work WHERE source_key = ? AND status IN ('pending', 'leased', 'started') AND (? IS NULL OR revision < ?)";

pub(super) const STALE_WORK_SQL: &str = "UPDATE extension_room_observation_work SET status = 'stale', terminal_category = ?, body = '', lease_id = NULL, lease_until_ms = NULL, settled_at_ms = ? WHERE source_key = ? AND status IN ('pending', 'leased', 'started') AND (? IS NULL OR revision < ?)";

pub(super) const STALE_PUBLICATIONS_SQL: &str = "UPDATE extension_room_publications SET status = 'stale', settled_at_ms = ? WHERE source_key = ? AND status = 'pending' AND (? IS NULL OR revision < ?) RETURNING id";

/// The revision bound of a staling and its three statements' parameters.
pub(super) struct StaleSource {
    key: String,
    revision: Option<i64>,
    category: &'static str,
    now_ms: i64,
}

impl StaleSource {
    pub(super) fn new(
        source_key: MessageKey,
        before_revision: Option<u64>,
        category: &'static str,
        now_ms: i64,
    ) -> Result<Self, ObservationError> {
        Ok(Self {
            key: source_key.to_storage().to_string(),
            revision: before_revision
                .map(i64::try_from)
                .transpose()
                .map_err(|_| ObservationError::Codec)?,
            category,
            now_ms,
        })
    }

    pub(super) fn pending_params(&self) -> Vec<Value> {
        crate::db_params![&self.key, self.revision, self.revision]
    }

    pub(super) fn work_params(&self) -> Vec<Value> {
        crate::db_params![
            self.category,
            self.now_ms,
            &self.key,
            self.revision,
            self.revision
        ]
    }

    pub(super) fn publication_params(&self) -> Vec<Value> {
        crate::db_params![self.now_ms, &self.key, self.revision, self.revision]
    }

    pub(super) fn category(&self) -> &'static str {
        self.category
    }

    pub(super) fn now_ms(&self) -> i64 {
        self.now_ms
    }
}

/// A work item the staling settled, by its stored columns.
pub(super) struct PendingWork {
    plugin: String,
    generation: i64,
    identity: String,
    room: String,
    message_key: String,
}

pub(super) fn pending_work(mut rows: Rows) -> Result<Vec<PendingWork>, ObservationError> {
    let mut pending = Vec::new();
    while let Some(row) = rows.next_row() {
        pending.push(PendingWork {
            plugin: row.get(0)?,
            generation: row.get(1)?,
            identity: row.get(2)?,
            room: row.get(3)?,
            message_key: row.get(4)?,
        });
    }
    Ok(pending)
}

impl PendingWork {
    pub(super) fn into_parts(
        self,
    ) -> Result<(RoomObservationSubscription, MessageKey), ObservationError> {
        let subscription = RoomObservationSubscription {
            plugin: PluginId::try_new(self.plugin).map_err(|_| ObservationError::Codec)?,
            generation: ObservationGeneration::try_new(
                u64::try_from(self.generation).map_err(|_| ObservationError::Codec)?,
            )
            .map_err(|_| ObservationError::Codec)?,
            identity: Sha256Digest::try_new(self.identity).map_err(|_| ObservationError::Codec)?,
            room: self.room.parse().map_err(|_| ObservationError::Codec)?,
        };
        let message_key = MessageKey::from_storage(
            Uuid::parse_str(&self.message_key).map_err(|_| ObservationError::Codec)?,
        );
        Ok((subscription, message_key))
    }
}

fn current_stanza_id(message: &Message, room: &BareJid) -> Option<StanzaId> {
    xep0359::extract_stanza_ids(message)
        .into_iter()
        .find(|id| id.by == *room)
        .and_then(|id| StanzaId::try_new(id.id).ok())
}

fn source_for_new_message(
    room: &BareJid,
    sender: &BareJid,
    stanza_id: StanzaId,
    origin_id: OriginId,
    body: &str,
    now: DateTime<Utc>,
) -> Result<RoomMessageSource, ObservationError> {
    let digest = body_digest(body)?;
    let observed_at = Timestamp::try_new(now.to_rfc3339()).map_err(|_| ObservationError::Codec)?;
    Ok(RoomMessageSource {
        room: room.clone(),
        revision_stanza_id: stanza_id.clone(),
        stanza_id,
        origin_id: Some(origin_id),
        sender: sender.clone(),
        revision: MessageRevision::new(0),
        body_digest: digest,
        observed_at,
    })
}

fn body_digest(body: &str) -> Result<Sha256Digest, ObservationError> {
    Sha256Digest::try_new(hex::encode(Sha256::digest(body.as_bytes())))
        .map_err(|_| ObservationError::Codec)
}

/// What `capture` derives from the accepted message before it reads the
/// database.
pub(super) struct CaptureInput<'a> {
    pub(super) key: MessageKey,
    pub(super) room: &'a BareJid,
    pub(super) message: &'a Message,
    pub(super) sender: &'a BareJid,
    intents: &'a [IngressEffectIntent],
    pub(super) now: DateTime<Utc>,
    pub(super) now_ms: i64,
    correction_target: Option<&'a xep0359::StanzaId>,
    /// Match the core room validator: malformed replace payloads are ordinary
    /// messages there and must not make optional observation abort the archive.
    correcting: bool,
}

/// The accepted message's wire body and its stanza id in the room.
pub(super) struct PreparedCapture<'a> {
    pub(super) body: &'a str,
    pub(super) stanza_id: StanzaId,
}

/// How the source stage of a capture ended.
pub(super) enum SourceStage {
    /// The message is not observed; every subscription records why.
    Refused(&'static str),
    /// The source is retracted or already past its first revision.
    Skipped,
    /// The source the work is scheduled for.
    Tracked(MessageKey, RoomMessageSource),
}

impl<'a> CaptureInput<'a> {
    pub(super) fn new(source: CapturedRoomSource<'a>) -> Self {
        let CapturedRoomSource {
            key,
            room,
            message,
            sender,
            intents,
            observed_at,
            correction_target,
        } = source;
        Self {
            key,
            room,
            message,
            sender,
            intents,
            now: observed_at,
            now_ms: observed_at.timestamp_millis(),
            correction_target,
            correcting: xep0308::extract_correction_from_message(message).is_some(),
        }
    }

    /// The stanza id whose sources a correction locks before anything else.
    pub(super) fn root_target(&self) -> Option<&'a str> {
        match self.correction_target {
            Some(target) if is_room_target(self.room, target) => Some(target.id.as_str()),
            _ => None,
        }
    }

    /// The frozen observers of this room, in plugin order.
    pub(super) fn candidates(&self) -> Vec<RoomObservationSubscription> {
        let mut subscriptions: Vec<_> = self
            .intents
            .iter()
            .filter_map(|intent| match intent {
                IngressEffectIntent::RoomObserver {
                    room: intent_room,
                    plugin,
                    generation,
                    identity,
                    ..
                } if intent_room == self.room => Some(RoomObservationSubscription {
                    plugin: plugin.clone(),
                    generation: *generation,
                    identity: identity.clone(),
                    room: self.room.clone(),
                }),
                _ => None,
            })
            .collect();
        subscriptions.sort_by_key(|subscription| subscription.plugin.as_str().to_string());
        subscriptions
    }

    /// A stale replica's frozen observer is no longer allowed to schedule
    /// provider work, but its accepted correction still advances the tracked
    /// source so a newer generation cannot publish a score for old content.
    pub(super) fn nothing_to_observe(&self, subscriptions: &[RoomObservationSubscription]) -> bool {
        subscriptions.is_empty() && !self.correcting
    }

    pub(super) fn prepare(&self) -> Result<PreparedCapture<'a>, &'static str> {
        let body = self
            .message
            .get_best_body(vec![])
            .map(|(_, body)| body.as_str())
            .unwrap_or("");
        let Some(stanza_id) = current_stanza_id(self.message, self.room) else {
            return Err("missing_room_stanza_id");
        };
        if body.trim().is_empty() && !self.correcting {
            return Err("empty_body");
        }
        Ok(PreparedCapture { body, stanza_id })
    }

    pub(super) fn is_correction(&self) -> bool {
        self.correcting
    }

    pub(super) fn correction_target(&self) -> Result<&'a xep0359::StanzaId, &'static str> {
        self.correction_target
            .ok_or("missing_authoritative_correction_target")
    }

    pub(super) fn origin_id(&self) -> Result<OriginId, &'static str> {
        xep0359::extract_origin_id(self.message)
            .and_then(|id| OriginId::try_new(id.id).ok())
            .ok_or("missing_origin_id")
    }

    /// Source identity hashes the accepted wire body. Only the observer's
    /// durable input excludes a supported structured reply fallback; archive
    /// content and correction invalidation retain the complete source revision.
    pub(super) fn observer_body(
        &self,
        prepared: &PreparedCapture<'_>,
    ) -> Result<waddle_extensions::DisplayText, &'static str> {
        observation_body(self.message, prepared.body).ok_or("empty_body")
    }
}

/// Advance a stored source to the revision `stanza_id` carries. `None` when
/// the stored source already is that revision.
pub(super) fn revised_source(
    stored: &RoomMessageSource,
    prepared: &PreparedCapture<'_>,
    now: DateTime<Utc>,
) -> Result<Option<RoomMessageSource>, ObservationError> {
    if stored.revision_stanza_id == prepared.stanza_id {
        return Ok(None);
    }
    let mut source = stored.clone();
    source.revision = MessageRevision::new(
        stored
            .revision
            .get()
            .checked_add(1)
            .ok_or(ObservationError::Codec)?,
    );
    source.revision_stanza_id = prepared.stanza_id.clone();
    source.body_digest = body_digest(prepared.body)?;
    source.observed_at =
        Timestamp::try_new(now.to_rfc3339()).map_err(|_| ObservationError::Codec)?;
    Ok(Some(source))
}

pub(super) const REVISE_SOURCE_SQL: &str = "UPDATE extension_room_sources SET revision = ?, revision_stanza_id = ?, source_json = ? WHERE source_key = ? AND retracted = 0";

pub(super) fn revise_source_params(
    key: MessageKey,
    source: &RoomMessageSource,
) -> Result<Vec<Value>, ObservationError> {
    Ok(crate::db_params![
        i64::try_from(source.revision.get()).map_err(|_| ObservationError::Codec)?,
        source.revision_stanza_id.as_str(),
        serde_json::to_string(source)?,
        key.to_storage().to_string()
    ])
}

/// A new message's source: the accepted identity and the digest of its body.
pub(super) fn new_message_source(
    input: &CaptureInput<'_>,
    prepared: &PreparedCapture<'_>,
    origin: OriginId,
) -> Result<RoomMessageSource, ObservationError> {
    source_for_new_message(
        input.room,
        input.sender,
        prepared.stanza_id.clone(),
        origin,
        prepared.body,
        input.now,
    )
}

pub(super) const INSERT_SOURCE_SQL: &str = "INSERT INTO extension_room_sources (source_key, room_jid, sender_jid, root_stanza_id, revision_stanza_id, root_origin_id, revision, source_json, retracted, captured_at_ms) VALUES (?, ?, ?, ?, ?, ?, 0, ?, 0, ?) ON CONFLICT (source_key) DO NOTHING";

pub(super) fn insert_source_params(
    input: &CaptureInput<'_>,
    source: &RoomMessageSource,
) -> Result<Vec<Value>, ObservationError> {
    Ok(crate::db_params![
        input.key.to_storage().to_string(),
        input.room.to_string(),
        input.sender.to_string(),
        source.stanza_id.as_str(),
        source.revision_stanza_id.as_str(),
        source.origin_id.as_ref().map(OriginId::as_str),
        serde_json::to_string(source)?,
        input.now_ms
    ])
}

/// What the row stored for a new message's key says about the source this
/// capture proposed: a conflicting identity is refused, a retracted or
/// already revised source is left alone.
pub(super) fn tracked_new_source(
    stored: Option<StoredSource>,
    proposed: &RoomMessageSource,
) -> Result<Option<RoomMessageSource>, ObservationError> {
    let stored = stored.ok_or(ObservationError::Database)?;
    if stored.source.room != proposed.room
        || stored.source.sender != proposed.sender
        || stored.source.stanza_id != proposed.stanza_id
        || stored.source.origin_id != proposed.origin_id
        || (stored.source.revision.get() == 0 && stored.source.body_digest != proposed.body_digest)
    {
        return Err(ObservationError::SourceConflict);
    }
    if stored.retracted || stored.source.revision.get() != 0 {
        return Ok(None);
    }
    Ok(Some(stored.source))
}

pub(super) const INSERT_WORK_SQL: &str = "INSERT INTO extension_room_observation_work (id, source_key, message_key, plugin_id, generation, identity, room_jid, revision, source_json, body, status, due_at_ms) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'pending', ?) ON CONFLICT (plugin_id, generation, room_jid, source_key, revision) DO NOTHING";

pub(super) fn insert_work_params(
    input: &CaptureInput<'_>,
    subscription: &RoomObservationSubscription,
    source_key: MessageKey,
    source: &RoomMessageSource,
    body: &waddle_extensions::DisplayText,
) -> Result<Vec<Value>, ObservationError> {
    let generation = i64::try_from(subscription.generation.get())
        .map_err(|_| ObservationError::GenerationOutOfRange)?;
    Ok(crate::db_params![
        Uuid::now_v7().to_string(),
        source_key.to_storage().to_string(),
        input.key.to_storage().to_string(),
        subscription.plugin.as_str(),
        generation,
        subscription.identity.as_str(),
        input.room.to_string(),
        i64::try_from(source.revision.get()).map_err(|_| ObservationError::Codec)?,
        serde_json::to_string(source)?,
        body.as_str(),
        input.now_ms
    ])
}

pub(super) const RETRACT_LOOKUP_SQL: &str = "SELECT source_key, source_json, retracted FROM extension_room_sources WHERE room_jid = ? AND (root_stanza_id = ? OR revision_stanza_id = ?)";

pub(super) fn retract_lookup_params(room: &BareJid, target: &xep0359::StanzaId) -> Vec<Value> {
    crate::db_params![room.to_string(), target.id.as_str(), target.id.as_str()]
}

pub(super) const RETRACT_SQL: &str =
    "UPDATE extension_room_sources SET retracted = 1 WHERE source_key = ?";
