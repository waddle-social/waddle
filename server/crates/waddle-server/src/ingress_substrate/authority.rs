use super::substrate::{
    lock_message_for_child_in_prepared_transaction, lock_message_for_child_in_write,
};
use super::{
    acquire_supported_epoch_lock_first, acquire_supported_epoch_lock_first_in_write,
    decode_stored_alias, discard_database_error, Database, IngressOrdinal, IngressSubstrateError,
    MessageKey, SemanticDigest, SmIngressId, Transaction, Uuid, WireHandledCount,
};
use crate::db::{Row, Rows, WriteTransaction};
use crate::ingress::room_manifest::{FrozenRoomManifest, StoredRoomManifest};
use crate::ingress_substrate::EnteredTransaction;
use xmpp_parsers::message::Message;

#[cfg(feature = "test-support")]
tokio::task_local! {
    static LOSE_POOLED_RECEIPT_COMMIT_ACK: std::cell::Cell<bool>;
}

#[cfg(feature = "test-support")]
pub(crate) async fn with_pooled_receipt_commit_ack_lost<T>(
    future: impl std::future::Future<Output = T>,
) -> T {
    LOSE_POOLED_RECEIPT_COMMIT_ACK
        .scope(std::cell::Cell::new(true), future)
        .await
}

/// Archive-only room metadata, never exposed through the live message accessor.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct MucArchiveContext {
    pub stanza_id: waddle_xmpp_core::xep0359::StanzaId,
    pub sender: Option<waddle_xmpp_core::mam::ArchivedMucSender>,
    pub nickname_generation: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvelopeVersion {
    V1,
    V2,
}

impl EnvelopeVersion {
    pub const fn to_storage(self) -> i32 {
        match self {
            Self::V1 => 1,
            Self::V2 => 2,
        }
    }
}

/// The typed message an accepted or rejected canonical row preserves for
/// post-commit reconstruction (RFC 0018 §3.3).
///
/// Serialization happens only in the substrate's storage-write adapter;
/// callers carry the typed message through planning, retries and replay.
#[derive(Debug, Clone, PartialEq)]
pub struct MessageEnvelope {
    version: EnvelopeVersion,
    message: Message,
    observer_request: Option<Message>,
    archive_contexts: Vec<MucArchiveContext>,
    room_manifest: Option<FrozenRoomManifest>,
}

impl MessageEnvelope {
    pub fn new(message: Message) -> Self {
        Self {
            version: EnvelopeVersion::V1,
            message,
            observer_request: None,
            archive_contexts: Vec::new(),
            room_manifest: None,
        }
    }

    pub fn version(&self) -> EnvelopeVersion {
        self.version
    }

    pub fn message(&self) -> &Message {
        &self.message
    }

    /// Preserve the original request shape while sharing its body and subjects
    /// with the canonical observed message. Room enrichment does not change either.
    pub fn with_room_observer(message: Message, mut request: Message) -> Self {
        request.bodies.clear();
        request.subjects.clear();
        Self {
            version: EnvelopeVersion::V1,
            message,
            observer_request: Some(request),
            archive_contexts: Vec::new(),
            room_manifest: None,
        }
    }

    pub fn room_observer_request(&self) -> Option<Message> {
        self.observer_request.as_ref().map(|request| {
            let mut request = request.clone();
            request.bodies = self.message.bodies.clone();
            request.subjects = self.message.subjects.clone();
            request
        })
    }

    pub fn room_manifest(&self) -> Option<&FrozenRoomManifest> {
        self.room_manifest.as_ref()
    }

    /// Once sealed, retries may only preserve the exact original manifest.
    pub fn with_room_manifest(
        mut self,
        manifest: FrozenRoomManifest,
    ) -> Result<Self, IngressSubstrateError> {
        match &self.room_manifest {
            Some(stored) if stored != &manifest => {
                return Err(IngressSubstrateError::MessageContentConflict);
            }
            Some(_) => {}
            None => self.room_manifest = Some(manifest),
        }
        self.version = EnvelopeVersion::V2;
        Ok(self)
    }

    fn preserve_room_manifest(&mut self, stored: &Self) -> Result<(), IngressSubstrateError> {
        if let Some(manifest) = &stored.room_manifest {
            match &self.room_manifest {
                Some(candidate) if candidate != manifest => {
                    return Err(IngressSubstrateError::MessageContentConflict);
                }
                Some(_) => {}
                None => self.room_manifest = Some(manifest.clone()),
            }
            self.version = EnvelopeVersion::V2;
        }
        Ok(())
    }

    pub(crate) fn archive_context(
        &self,
        stanza_id: &waddle_xmpp_core::xep0359::StanzaId,
    ) -> Option<&MucArchiveContext> {
        self.archive_contexts
            .iter()
            .find(|context| &context.stanza_id == stanza_id)
    }

    pub(crate) fn with_archive_context(mut self, context: MucArchiveContext) -> Self {
        self.archive_contexts.push(context);
        self
    }

    fn preserve_archive_contexts(&mut self, stored: &Self) -> Result<(), IngressSubstrateError> {
        for context in &stored.archive_contexts {
            match self.archive_context(&context.stanza_id) {
                Some(candidate) if candidate != context => {
                    return Err(IngressSubstrateError::MessageContentConflict);
                }
                Some(_) => {}
                None => self.archive_contexts.push(context.clone()),
            }
        }
        Ok(())
    }

    pub(super) fn from_storage(
        version: i64,
        bytes: Vec<u8>,
    ) -> Result<Self, IngressSubstrateError> {
        let (version, stored, room_manifest) = match version {
            1 => {
                let stored: StoredEnvelopeV1 = serde_json::from_slice(&bytes)
                    .map_err(|_| IngressSubstrateError::InvalidStoredEnvelope)?;
                (EnvelopeVersion::V1, stored, None)
            }
            2 => {
                let stored: StoredEnvelopeV2 = serde_json::from_slice(&bytes)
                    .map_err(|_| IngressSubstrateError::InvalidStoredEnvelope)?;
                let manifest = stored.room_manifest.into_domain()?;
                (
                    EnvelopeVersion::V2,
                    StoredEnvelopeV1 {
                        message: stored.message,
                        observer_request: stored.observer_request,
                        archive_contexts: stored.archive_contexts,
                    },
                    Some(manifest),
                )
            }
            _ => return Err(IngressSubstrateError::InvalidStoredEnvelope),
        };
        if stored
            .archive_contexts
            .iter()
            .enumerate()
            .any(|(index, context)| {
                stored.archive_contexts[index + 1..]
                    .iter()
                    .any(|other| other.stanza_id == context.stanza_id)
            })
        {
            return Err(IngressSubstrateError::InvalidStoredEnvelope);
        }
        let observer_request = stored
            .observer_request
            .as_deref()
            .map(parse_envelope_message)
            .transpose()?;
        if observer_request
            .as_ref()
            .is_some_and(|request| !request.bodies.is_empty() || !request.subjects.is_empty())
        {
            return Err(IngressSubstrateError::InvalidStoredEnvelope);
        }
        Ok(Self {
            version,
            message: parse_envelope_message(&stored.message)?,
            observer_request,
            archive_contexts: stored.archive_contexts,
            room_manifest,
        })
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredEnvelopeV1 {
    message: String,
    observer_request: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    archive_contexts: Vec<MucArchiveContext>,
}

/// Sealed room authority is a separate format. V1 stays readable by legacy
/// readers; V2 requires the seal rather than accepting an unsealed fallback.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredEnvelopeV2 {
    message: String,
    observer_request: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    archive_contexts: Vec<MucArchiveContext>,
    room_manifest: StoredRoomManifest,
}

fn parse_envelope_message(text: &str) -> Result<Message, IngressSubstrateError> {
    waddle_xmpp::parser::message_from_string(text)
        .map_err(|_| IngressSubstrateError::InvalidStoredEnvelope)
}

/// Encode only where the typed envelope crosses into database storage.
pub(super) fn serialize_envelope(
    envelope: &MessageEnvelope,
) -> Result<Vec<u8>, IngressSubstrateError> {
    let encode = |message: &Message| {
        waddle_xmpp::parser::message_to_string(message)
            .map_err(|_| IngressSubstrateError::InvalidStoredEnvelope)
    };
    let message = encode(envelope.message())?;
    let observer_request = envelope.observer_request.as_ref().map(encode).transpose()?;
    let archive_contexts = envelope.archive_contexts.clone();
    match (envelope.version, envelope.room_manifest.as_ref()) {
        (EnvelopeVersion::V1, None) => serde_json::to_vec(&StoredEnvelopeV1 {
            message,
            observer_request,
            archive_contexts,
        }),
        (EnvelopeVersion::V2, Some(manifest)) => serde_json::to_vec(&StoredEnvelopeV2 {
            message,
            observer_request,
            archive_contexts,
            room_manifest: StoredRoomManifest::from_domain(manifest)?,
        }),
        _ => return Err(IngressSubstrateError::InvalidStoredEnvelope),
    }
    .map_err(|_| IngressSubstrateError::InvalidStoredEnvelope)
}

/// Attach the owner's canonical room payload under the canonical row lock.
/// The caller proves first MUC acceptance from recorded authority. Existing
/// observer-only context remains immutable across retries.
pub async fn record_room_canonical_envelope(
    tx: &mut EnteredTransaction<'_>,
    key: MessageKey,
    envelope: &MessageEnvelope,
) -> Result<(), IngressSubstrateError> {
    record_room_envelope_in_prepared_transaction(tx, key, envelope).await
}

pub(crate) async fn record_room_envelope_in_prepared_transaction(
    tx: &mut EnteredTransaction<'_>,
    key: MessageKey,
    envelope: &MessageEnvelope,
) -> Result<(), IngressSubstrateError> {
    acquire_supported_epoch_lock_first(tx).await?;
    if !lock_message_for_child_in_prepared_transaction(tx, key).await? {
        return Err(IngressSubstrateError::MessageContentConflict);
    }
    let stored = load_envelope_in_prepared_transaction(tx, key)
        .await?
        .ok_or(IngressSubstrateError::MessageContentConflict)?;
    let Some(updated) = room_envelope_update(key, &stored, envelope)? else {
        return Ok(());
    };
    tx.execute(
        ROOM_ENVELOPE_UPDATE_SQLITE,
        room_envelope_params(key, &updated)?,
    )
    .await
    .map_err(discard_database_error)?;
    Ok(())
}

/// [`record_room_envelope_in_prepared_transaction`] inside a synchronous
/// write closure: the same statements and the same decision.
pub(crate) fn record_room_envelope_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    key: MessageKey,
    envelope: &MessageEnvelope,
) -> Result<(), IngressSubstrateError> {
    acquire_supported_epoch_lock_first_in_write(tx)?;
    if !lock_message_for_child_in_write(tx, key)? {
        return Err(IngressSubstrateError::MessageContentConflict);
    }
    let stored =
        load_envelope_in_write(tx, key)?.ok_or(IngressSubstrateError::MessageContentConflict)?;
    let Some(updated) = room_envelope_update(key, &stored, envelope)? else {
        return Ok(());
    };
    tx.execute(
        ROOM_ENVELOPE_UPDATE_SQLITE,
        room_envelope_params(key, &updated)?,
    )
    .map_err(discard_database_error)?;
    Ok(())
}

const ROOM_ENVELOPE_UPDATE_SQLITE: &str =
    "UPDATE ingress_messages SET envelope_version = ?, envelope = ? WHERE message_key = ?";

fn room_envelope_params(
    key: MessageKey,
    updated: &MessageEnvelope,
) -> Result<Vec<crate::db::Value>, IngressSubstrateError> {
    Ok(crate::db_params![
        updated.version().to_storage(),
        serialize_envelope(updated)?,
        key.to_storage().to_string()
    ])
}

/// The envelope a room attachment leaves stored, or `None` when the stored one
/// already is it. Existing observer-only context and a sealed manifest stay
/// immutable across retries.
fn room_envelope_update(
    key: MessageKey,
    stored: &MessageEnvelope,
    envelope: &MessageEnvelope,
) -> Result<Option<MessageEnvelope>, IngressSubstrateError> {
    if stored.room_manifest().is_some() && envelope.message() != stored.message() {
        return Err(IngressSubstrateError::MessageContentConflict);
    }
    if envelope
        .room_manifest()
        .is_some_and(|manifest| manifest.message_key() != key)
    {
        return Err(IngressSubstrateError::MessageContentConflict);
    }
    let mut updated = if stored.observer_request.is_some() {
        let mut original = stored.clone();
        original.preserve_archive_contexts(envelope)?;
        original.preserve_room_manifest(envelope)?;
        original
    } else {
        envelope.clone()
    };
    updated.preserve_archive_contexts(stored)?;
    updated.preserve_room_manifest(stored)?;
    Ok((updated != *stored).then_some(updated))
}

#[cfg(test)]
mod room_manifest_tests {
    use super::*;
    use crate::ingress::RoomManifestSnapshot;
    use waddle_xmpp::ingress::{EffectMessageIdentity, IngressEffectIntent};
    use waddle_xmpp::muc::durable::AdminMutationId;
    use waddle_xmpp::muc::room_actor::OccupancyWatermark;

    fn envelope() -> MessageEnvelope {
        let room = "room@conference.example.com"
            .parse::<jid::BareJid>()
            .expect("room");
        let target = "alice@example.com/phone"
            .parse::<jid::FullJid>()
            .expect("target");
        let intents = vec![IngressEffectIntent::RouteDirect {
            recipient: target.to_bare(),
            fanout: vec![target.clone()],
            route_identity: EffectMessageIdentity::capture_ordinal(0),
            prepared: None,
        }];
        let snapshot = RoomManifestSnapshot {
            seats: Vec::new(),
            host_no_transport: Vec::new(),
            coordinates: None,
            occupancy_incarnation: AdminMutationId::generate(),
            occupants: vec![(target, OccupancyWatermark::from_revision(7))],
        };
        let manifest = FrozenRoomManifest::build(
            MessageKey::new(),
            room.clone(),
            waddle_xmpp_core::xep0359::StanzaId::new("room-stanza", room.into()),
            &snapshot,
            None,
            &intents,
        )
        .expect("freeze manifest");
        MessageEnvelope::new(Message::new(None))
            .with_room_manifest(manifest)
            .expect("seal")
    }

    #[test]
    fn manifest_codec_preserves_children_and_rejects_changed_keys_or_duplicate_targets() {
        let envelope = envelope();
        assert_eq!(envelope.version().to_storage(), 2);
        let bytes = serialize_envelope(&envelope).expect("serialize manifest");
        assert_eq!(
            MessageEnvelope::from_storage(2, bytes.clone()).expect("restore"),
            envelope
        );
        let stored: serde_json::Value = serde_json::from_slice(&bytes).expect("stored envelope");
        for mutate in ["key", "duplicate", "occupancy", "canonical-key"] {
            let mut changed = stored.clone();
            let manifest = &mut changed["room_manifest"];
            match mutate {
                "key" => {
                    manifest["children"][1]["delivery_key"] =
                        serde_json::json!(uuid::Uuid::new_v4())
                }
                "duplicate" => {
                    let child = manifest["children"][1].clone();
                    manifest["children"]
                        .as_array_mut()
                        .expect("children")
                        .push(child);
                }
                "occupancy" => manifest["children"][0]["occupancy"] = serde_json::json!(7),
                "canonical-key" => {
                    manifest["message_key"] = serde_json::json!(uuid::Uuid::new_v4())
                }
                _ => unreachable!(),
            }
            assert!(
                matches!(
                    MessageEnvelope::from_storage(
                        2,
                        serde_json::to_vec(&changed).expect("encode changed")
                    ),
                    Err(IngressSubstrateError::InvalidStoredEnvelope)
                ),
                "{mutate}"
            );
        }
    }

    #[test]
    fn envelope_versions_keep_unsealed_v1_and_require_a_manifest_for_v2() {
        let unsealed = MessageEnvelope::new(Message::new(None));
        let bytes = serialize_envelope(&unsealed).expect("serialize V1");
        assert_eq!(unsealed.version().to_storage(), 1);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&bytes).expect("JSON"),
            serde_json::json!({
                "message": waddle_xmpp::parser::message_to_string(unsealed.message()).expect("XML"),
                "observer_request": null
            })
        );
        assert_eq!(
            MessageEnvelope::from_storage(1, bytes.clone()).expect("V1"),
            unsealed
        );
        assert!(matches!(
            MessageEnvelope::from_storage(2, bytes),
            Err(IngressSubstrateError::InvalidStoredEnvelope)
        ));
        let sealed = envelope();
        let sealed_bytes = serialize_envelope(&sealed).expect("serialize V2");
        assert!(matches!(
            MessageEnvelope::from_storage(1, sealed_bytes.clone()),
            Err(IngressSubstrateError::InvalidStoredEnvelope)
        ));
        assert!(matches!(
            MessageEnvelope::from_storage(3, sealed_bytes.clone()),
            Err(IngressSubstrateError::InvalidStoredEnvelope)
        ));
        let mut null_manifest: serde_json::Value =
            serde_json::from_slice(&sealed_bytes).expect("V2 JSON");
        null_manifest["room_manifest"] = serde_json::Value::Null;
        assert!(matches!(
            MessageEnvelope::from_storage(2, serde_json::to_vec(&null_manifest).expect("JSON")),
            Err(IngressSubstrateError::InvalidStoredEnvelope)
        ));
        assert!(matches!(
            MessageEnvelope::from_storage(1, serde_json::to_vec(&null_manifest).expect("JSON")),
            Err(IngressSubstrateError::InvalidStoredEnvelope)
        ));
    }

    #[test]
    fn observer_enrichment_preserves_seal_and_rejects_replacement_manifest() {
        let original = envelope();
        let mut observer = MessageEnvelope::with_room_observer(
            original.message().clone(),
            original.message().clone(),
        );
        observer
            .preserve_room_manifest(&original)
            .expect("preserve seal");
        assert_eq!(observer.room_manifest(), original.room_manifest());
        assert_eq!(observer.version().to_storage(), 2);
        assert_eq!(
            MessageEnvelope::from_storage(2, serialize_envelope(&observer).expect("serialize"))
                .expect("restore observer"),
            observer
        );
        assert!(matches!(
            observer.preserve_room_manifest(&envelope()),
            Err(IngressSubstrateError::MessageContentConflict)
        ));
    }
}

/// Stable effect codec discriminator carried by receipt identities.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EffectReceiptKind(i32);

impl EffectReceiptKind {
    pub const fn from_storage(value: i32) -> Self {
        Self(value)
    }
    pub const fn to_storage(self) -> i32 {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrontierOutcome {
    Advanced,
    Idempotent,
    Stale { stored: u64 },
}

pub async fn load_envelope(
    tx: &mut Transaction<'_>,
    key: MessageKey,
) -> Result<Option<MessageEnvelope>, IngressSubstrateError> {
    load_envelope_in_prepared_transaction(tx, key).await
}

const LOAD_ENVELOPE_SQLITE: &str =
    "SELECT envelope_version, envelope FROM ingress_messages WHERE message_key = ?";

pub(crate) async fn load_envelope_in_prepared_transaction(
    tx: &mut Transaction<'_>,
    key: MessageKey,
) -> Result<Option<MessageEnvelope>, IngressSubstrateError> {
    let mut rows = tx
        .query(
            LOAD_ENVELOPE_SQLITE,
            crate::db_params![key.to_storage().to_string()],
        )
        .await
        .map_err(discard_database_error)?;
    decode_envelope_row(key, rows.next().await.map_err(discard_database_error)?)
}

/// [`load_envelope_in_prepared_transaction`] on a synchronous write closure.
pub(crate) fn load_envelope_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    key: MessageKey,
) -> Result<Option<MessageEnvelope>, IngressSubstrateError> {
    let row = tx
        .query_one(
            LOAD_ENVELOPE_SQLITE,
            crate::db_params![key.to_storage().to_string()],
        )
        .map_err(discard_database_error)?;
    decode_envelope_row(key, row)
}

fn decode_envelope_row(
    key: MessageKey,
    row: Option<Row>,
) -> Result<Option<MessageEnvelope>, IngressSubstrateError> {
    let Some(row) = row else {
        return Ok(None);
    };
    let version: Option<i64> = row.get(0).map_err(discard_database_error)?;
    let bytes: Option<Vec<u8>> = row.get(1).map_err(discard_database_error)?;
    decode_envelope(key, version, bytes)
}

fn decode_envelope(
    key: MessageKey,
    version: Option<i64>,
    bytes: Option<Vec<u8>>,
) -> Result<Option<MessageEnvelope>, IngressSubstrateError> {
    match (version, bytes) {
        (None, None) => Ok(None),
        (Some(version), Some(bytes)) => {
            let envelope = MessageEnvelope::from_storage(version, bytes)?;
            if envelope
                .room_manifest()
                .is_some_and(|manifest| manifest.message_key() != key)
            {
                return Err(IngressSubstrateError::InvalidStoredEnvelope);
            }
            Ok(Some(envelope))
        }
        _ => Err(IngressSubstrateError::InvalidStoredEnvelope),
    }
}

const WIRE_GENERATION_SQLITE: &str =
    "SELECT checkpoint_h, wire_generation FROM ingress_sm_streams WHERE sm_ingress_id = ?";
const WIRE_BINDING_SQLITE: &str = "SELECT message_key, ingress_ordinal FROM ingress_sm_refs WHERE sm_ingress_id = ? AND wire_generation = ? AND wire_h = ?";
const FRONTIER_READ_SQLITE: &str =
    "SELECT handled_ordinal FROM ingress_sm_streams WHERE sm_ingress_id = ?";
const FRONTIER_WRITE_SQLITE: &str = "UPDATE ingress_sm_streams SET handled_ordinal = ?, row_revision = row_revision + 1, updated_at = CURRENT_TIMESTAMP WHERE sm_ingress_id = ? AND handled_ordinal = ?";
const CHECKPOINT_READ_SQLITE: &str =
    "SELECT checkpoint_h FROM ingress_sm_streams WHERE sm_ingress_id = ?";
const CHECKPOINT_WRITE_SQLITE: &str = "UPDATE ingress_sm_streams SET checkpoint_h = ?, wire_generation = wire_generation + ? WHERE sm_ingress_id = ?";

fn stream_params(id: SmIngressId) -> Vec<crate::db::Value> {
    crate::db_params![id.to_storage().to_string()]
}

/// The one row a stream read must return: a missing stream and a duplicated
/// row are both refused.
fn single_stream_row(mut rows: Rows) -> Result<Row, IngressSubstrateError> {
    let row = rows
        .next_row()
        .ok_or(IngressSubstrateError::StreamMissing)?;
    if rows.next_row().is_some() {
        return Err(IngressSubstrateError::InvalidDefinerApiResult);
    }
    Ok(row)
}

/// Resolve a reserved wire count within the checkpoint's unambiguous SM window.
/// Pending messages may already belong to the next wrap while an earlier IQ
/// keeps the checkpoint behind; replays can likewise belong to the prior wrap.
fn resolve_wire_generation(rows: Rows, h: WireHandledCount) -> Result<i64, IngressSubstrateError> {
    let row = single_stream_row(rows)?;
    let checkpoint: i64 = row.get(0).map_err(discard_database_error)?;
    let generation: i64 = row.get(1).map_err(discard_database_error)?;
    let checkpoint =
        u32::try_from(checkpoint).map_err(|_| IngressSubstrateError::InvalidStoredStream)?;
    let h = h.to_storage();
    let latest = waddle_xmpp::stream_management::sequence::max_in_window(checkpoint, h);
    let generation = if h < checkpoint && latest == h {
        generation.checked_add(1)
    } else if h > checkpoint && latest == checkpoint {
        generation.checked_sub(1)
    } else {
        Some(generation)
    };
    generation
        .filter(|value| *value >= 0)
        .ok_or(IngressSubstrateError::InvalidStoredStream)
}

pub(super) async fn wire_generation(
    tx: &mut EnteredTransaction<'_>,
    id: SmIngressId,
    h: WireHandledCount,
) -> Result<i64, IngressSubstrateError> {
    let rows = tx
        .query(WIRE_GENERATION_SQLITE, stream_params(id))
        .await
        .map_err(discard_database_error)?;
    resolve_wire_generation(rows, h)
}

/// [`wire_generation`] on a synchronous write closure.
pub(super) fn wire_generation_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    id: SmIngressId,
    h: WireHandledCount,
) -> Result<i64, IngressSubstrateError> {
    let rows = tx
        .query(WIRE_GENERATION_SQLITE, stream_params(id))
        .map_err(discard_database_error)?;
    resolve_wire_generation(rows, h)
}

pub async fn lookup_wire_binding(
    tx: &mut EnteredTransaction<'_>,
    id: SmIngressId,
    h: WireHandledCount,
) -> Result<Option<(MessageKey, IngressOrdinal)>, IngressSubstrateError> {
    lookup_wire_binding_in_prepared_transaction(tx, id, h).await
}

fn wire_binding_params(
    id: SmIngressId,
    generation: i64,
    h: WireHandledCount,
) -> Vec<crate::db::Value> {
    crate::db_params![
        id.to_storage().to_string(),
        generation,
        i64::from(h.to_storage())
    ]
}

fn decode_wire_binding(
    row: Option<Row>,
) -> Result<Option<(MessageKey, IngressOrdinal)>, IngressSubstrateError> {
    let Some(row) = row else {
        return Ok(None);
    };
    let key: String = row.get(0).map_err(discard_database_error)?;
    let ordinal: String = row.get(1).map_err(discard_database_error)?;
    let key = key
        .parse::<Uuid>()
        .map(MessageKey::from_storage)
        .map_err(|_| IngressSubstrateError::InvalidStoredMessageKey)?;
    let ordinal = ordinal
        .parse::<u64>()
        .ok()
        .and_then(|value| IngressOrdinal::from_storage(value).ok())
        .ok_or(IngressSubstrateError::InvalidStoredStream)?;
    Ok(Some((key, ordinal)))
}

pub(crate) async fn lookup_wire_binding_in_prepared_transaction(
    tx: &mut EnteredTransaction<'_>,
    id: SmIngressId,
    h: WireHandledCount,
) -> Result<Option<(MessageKey, IngressOrdinal)>, IngressSubstrateError> {
    let generation = wire_generation(tx, id, h).await?;
    let mut rows = tx
        .query(WIRE_BINDING_SQLITE, wire_binding_params(id, generation, h))
        .await
        .map_err(discard_database_error)?;
    decode_wire_binding(rows.next().await.map_err(discard_database_error)?)
}

/// [`lookup_wire_binding_in_prepared_transaction`] on a synchronous write
/// closure.
pub(crate) fn lookup_wire_binding_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    id: SmIngressId,
    h: WireHandledCount,
) -> Result<Option<(MessageKey, IngressOrdinal)>, IngressSubstrateError> {
    let generation = wire_generation_in_write(tx, id, h)?;
    decode_wire_binding(
        tx.query_one(WIRE_BINDING_SQLITE, wire_binding_params(id, generation, h))
            .map_err(discard_database_error)?,
    )
}

pub async fn advance_frontier(
    tx: &mut EnteredTransaction<'_>,
    id: SmIngressId,
    offered: IngressOrdinal,
    checkpoint_h: WireHandledCount,
) -> Result<FrontierOutcome, IngressSubstrateError> {
    advance_frontier_in_prepared_transaction(tx, id, offered, checkpoint_h).await
}

/// What the stored frontier leaves to do for an offered ordinal: nothing
/// (already there, or not contiguous), or the compare-and-set from `stored`.
enum FrontierStep {
    Done(FrontierOutcome),
    Advance { stored: u64 },
}

fn frontier_step(
    rows: Rows,
    offered: IngressOrdinal,
) -> Result<FrontierStep, IngressSubstrateError> {
    let stored: String = single_stream_row(rows)?
        .get(0)
        .map_err(discard_database_error)?;
    let stored = stored
        .parse::<u64>()
        .map_err(|_| IngressSubstrateError::InvalidStoredStream)?;
    let offered = offered.to_storage();
    Ok(if stored >= offered {
        FrontierStep::Done(FrontierOutcome::Idempotent)
    } else if stored != offered - 1 {
        FrontierStep::Done(FrontierOutcome::Stale { stored })
    } else {
        FrontierStep::Advance { stored }
    })
}

fn frontier_write_params(
    id: SmIngressId,
    offered: IngressOrdinal,
    stored: u64,
) -> Vec<crate::db::Value> {
    crate::db_params![
        offered.to_storage().to_string(),
        id.to_storage().to_string(),
        stored.to_string()
    ]
}

/// A compare-and-set that changed no row lost to a concurrent advance.
fn frontier_written(changed: u64, stored: u64) -> Option<FrontierOutcome> {
    (changed != 1).then_some(FrontierOutcome::Stale { stored })
}

pub(crate) async fn advance_frontier_in_prepared_transaction(
    tx: &mut EnteredTransaction<'_>,
    id: SmIngressId,
    offered: IngressOrdinal,
    checkpoint_h: WireHandledCount,
) -> Result<FrontierOutcome, IngressSubstrateError> {
    acquire_supported_epoch_lock_first(tx).await?;
    let rows = tx
        .query(FRONTIER_READ_SQLITE, stream_params(id))
        .await
        .map_err(discard_database_error)?;
    let stored = match frontier_step(rows, offered)? {
        FrontierStep::Done(outcome) => return Ok(outcome),
        FrontierStep::Advance { stored } => stored,
    };
    let changed = tx
        .execute(
            FRONTIER_WRITE_SQLITE,
            frontier_write_params(id, offered, stored),
        )
        .await
        .map_err(discard_database_error)?;
    if let Some(outcome) = frontier_written(changed, stored) {
        return Ok(outcome);
    }
    flush_checkpoint_in_prepared_transaction(tx, id, checkpoint_h).await?;
    Ok(FrontierOutcome::Advanced)
}

/// [`advance_frontier_in_prepared_transaction`] on a synchronous write
/// closure: the same statements in the same order and the same outcome.
pub(crate) fn advance_frontier_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    id: SmIngressId,
    offered: IngressOrdinal,
    checkpoint_h: WireHandledCount,
) -> Result<FrontierOutcome, IngressSubstrateError> {
    acquire_supported_epoch_lock_first_in_write(tx)?;
    let rows = tx
        .query(FRONTIER_READ_SQLITE, stream_params(id))
        .map_err(discard_database_error)?;
    let stored = match frontier_step(rows, offered)? {
        FrontierStep::Done(outcome) => return Ok(outcome),
        FrontierStep::Advance { stored } => stored,
    };
    let changed = tx
        .execute(
            FRONTIER_WRITE_SQLITE,
            frontier_write_params(id, offered, stored),
        )
        .map_err(discard_database_error)?;
    if let Some(outcome) = frontier_written(changed, stored) {
        return Ok(outcome);
    }
    flush_checkpoint_in_write(tx, id, checkpoint_h)?;
    Ok(FrontierOutcome::Advanced)
}

pub async fn flush_checkpoint(
    tx: &mut EnteredTransaction<'_>,
    id: SmIngressId,
    h: WireHandledCount,
) -> Result<(), IngressSubstrateError> {
    flush_checkpoint_in_prepared_transaction(tx, id, h).await
}

/// The checkpoint write a flush of `h` over the stored one requires, if any,
/// as the parameters of [`CHECKPOINT_WRITE_SQLITE`]. A delayed ACK flush from
/// a displaced connection must never rewind the checkpoint committed by its
/// replacement, including across counter wrap.
fn checkpoint_write(
    rows: Rows,
    id: SmIngressId,
    h: WireHandledCount,
) -> Result<Option<Vec<crate::db::Value>>, IngressSubstrateError> {
    let stored: i64 = single_stream_row(rows)?
        .get(0)
        .map_err(discard_database_error)?;
    let stored = u32::try_from(stored).map_err(|_| IngressSubstrateError::InvalidStoredStream)?;
    let offered = waddle_xmpp::stream_management::sequence::max_in_window(stored, h.to_storage());
    Ok((offered != stored).then(|| {
        crate::db_params![
            i64::from(offered),
            i64::from(offered < stored),
            id.to_storage().to_string()
        ]
    }))
}

pub(crate) async fn flush_checkpoint_in_prepared_transaction(
    tx: &mut EnteredTransaction<'_>,
    id: SmIngressId,
    h: WireHandledCount,
) -> Result<(), IngressSubstrateError> {
    acquire_supported_epoch_lock_first(tx).await?;
    let rows = tx
        .query(CHECKPOINT_READ_SQLITE, stream_params(id))
        .await
        .map_err(discard_database_error)?;
    if let Some(params) = checkpoint_write(rows, id, h)? {
        tx.execute(CHECKPOINT_WRITE_SQLITE, params)
            .await
            .map_err(discard_database_error)?;
    }
    Ok(())
}

/// [`flush_checkpoint_in_prepared_transaction`] on a synchronous write
/// closure.
pub(crate) fn flush_checkpoint_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    id: SmIngressId,
    h: WireHandledCount,
) -> Result<(), IngressSubstrateError> {
    acquire_supported_epoch_lock_first_in_write(tx)?;
    let rows = tx
        .query(CHECKPOINT_READ_SQLITE, stream_params(id))
        .map_err(discard_database_error)?;
    if let Some(params) = checkpoint_write(rows, id, h)? {
        tx.execute(CHECKPOINT_WRITE_SQLITE, params)
            .map_err(discard_database_error)?;
    }
    Ok(())
}

pub async fn load_stream_checkpoint(
    tx: &mut EnteredTransaction<'_>,
    id: SmIngressId,
) -> Result<Option<WireHandledCount>, IngressSubstrateError> {
    load_stream_checkpoint_in_prepared_transaction(tx, id).await
}

pub(crate) async fn load_stream_checkpoint_in_prepared_transaction(
    tx: &mut EnteredTransaction<'_>,
    id: SmIngressId,
) -> Result<Option<WireHandledCount>, IngressSubstrateError> {
    const SQLITE: &str = "SELECT checkpoint_h FROM ingress_sm_streams WHERE sm_ingress_id = ?";
    let sql = SQLITE;
    let mut rows = tx
        .query(sql, crate::db_params![id.to_storage().to_string()])
        .await
        .map_err(discard_database_error)?;
    let Some(row) = rows.next().await.map_err(discard_database_error)? else {
        return Ok(None);
    };
    let value: i64 = row.get(0).map_err(discard_database_error)?;
    u32::try_from(value)
        .map(WireHandledCount::from_storage)
        .map(Some)
        .map_err(|_| IngressSubstrateError::InvalidStoredStream)
}

/// Record one effect receipt as its own writer command.
pub async fn record_receipt_pooled(
    db: &Database,
    key: MessageKey,
    kind: EffectReceiptKind,
    hash: &[u8; 32],
) -> Result<(), IngressSubstrateError> {
    let hash = *hash;
    waddle_db::settled::write_committed(db, discard_database_error, move |tx| {
        record_receipt_in_write(tx, key, kind, &hash)
    })
    .await
}

/// [`record_receipt_pooled`] of a receipt this database may not owe: recorded
/// when the intent it settles is stored here, and otherwise `false`. The
/// receipts of a retained frame outlive the message they name, and a frame
/// from another tenant names a message of that tenant's database.
pub(crate) async fn record_owed_receipt_pooled(
    db: &Database,
    key: MessageKey,
    kind: EffectReceiptKind,
    hash: &[u8; 32],
) -> Result<bool, IngressSubstrateError> {
    let hash = *hash;
    waddle_db::settled::write_committed(db, discard_database_error, move |tx| {
        let owed = tx
            .query_one(INTENT_EXISTS_SQL, record_receipt_params(key, kind, &hash))
            .map_err(discard_database_error)?
            .is_some();
        if owed {
            record_receipt_in_write(tx, key, kind, &hash)?;
        }
        Ok(owed)
    })
    .await
}

const INTENT_EXISTS_SQL: &str = "SELECT 1 FROM ingress_effect_intents WHERE message_key = ? AND kind = ? AND semantic_identity_hash = ?";

const RECORD_RECEIPT_SQL: &str = "INSERT INTO ingress_effect_receipts (message_key, kind, semantic_identity_hash) VALUES (?, ?, ?) ON CONFLICT (message_key, kind, semantic_identity_hash) DO NOTHING";

fn record_receipt_params(
    key: MessageKey,
    kind: EffectReceiptKind,
    hash: &[u8; 32],
) -> Vec<crate::db::Value> {
    crate::db_params![
        key.to_storage().to_string(),
        kind.to_storage(),
        hash.to_vec()
    ]
}

pub async fn record_receipt(
    tx: &mut EnteredTransaction<'_>,
    key: MessageKey,
    kind: EffectReceiptKind,
    hash: &[u8; 32],
) -> Result<(), IngressSubstrateError> {
    acquire_supported_epoch_lock_first(tx).await?;
    tx.execute(RECORD_RECEIPT_SQL, record_receipt_params(key, kind, hash))
        .await
        .map_err(discard_database_error)?;
    Ok(())
}

/// [`record_receipt`] inside a synchronous write closure: the same epoch
/// check and the same statement.
pub(crate) fn record_receipt_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    key: MessageKey,
    kind: EffectReceiptKind,
    hash: &[u8; 32],
) -> Result<(), IngressSubstrateError> {
    acquire_supported_epoch_lock_first_in_write(tx)?;
    tx.execute(RECORD_RECEIPT_SQL, record_receipt_params(key, kind, hash))
        .map_err(discard_database_error)?;
    Ok(())
}

/// Number of completion receipts recorded for one canonical row, read on a
/// plain pooled connection so maintenance accounting never waits on a lock.
pub async fn receipts_complete(
    tx: &mut EnteredTransaction<'_>,
    key: MessageKey,
) -> Result<bool, IngressSubstrateError> {
    let mut rows = tx
        .query(
            RECEIPTS_COMPLETE_SQLITE,
            crate::db_params![key.to_storage().to_string()],
        )
        .await
        .map_err(discard_database_error)?;
    rows.next()
        .await
        .map_err(discard_database_error)?
        .ok_or(IngressSubstrateError::InvalidStoredStream)?
        .get(0)
        .map_err(discard_database_error)
}

/// [`receipts_complete`] inside a synchronous write closure.
pub(crate) fn receipts_complete_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    key: MessageKey,
) -> Result<bool, IngressSubstrateError> {
    tx.query_one(
        RECEIPTS_COMPLETE_SQLITE,
        crate::db_params![key.to_storage().to_string()],
    )
    .map_err(discard_database_error)?
    .ok_or(IngressSubstrateError::InvalidStoredStream)?
    .get(0)
    .map_err(discard_database_error)
}

const RECEIPTS_COMPLETE_SQLITE: &str = "SELECT NOT EXISTS (SELECT 1 FROM ingress_effect_intents i WHERE i.message_key = ? AND NOT EXISTS (SELECT 1 FROM ingress_effect_receipts r WHERE r.message_key = i.message_key AND r.kind = i.kind AND r.semantic_identity_hash = i.semantic_identity_hash))";

/// The canonical lock makes envelope completion and concurrent retries atomic.
pub(super) async fn complete_message_envelope(
    tx: &mut EnteredTransaction<'_>,
    key: MessageKey,
    digest: &SemanticDigest,
    envelope: Option<&MessageEnvelope>,
) -> Result<(), IngressSubstrateError> {
    let mut rows = tx
        .query(
            MESSAGE_DIGEST_SQLITE,
            crate::db_params![key.to_storage().to_string()],
        )
        .await
        .map_err(discard_database_error)?;
    let row = rows.next().await.map_err(discard_database_error)?;
    drop(rows);
    check_stored_digest(row, digest)?;
    let Some(envelope) = envelope else {
        return Ok(());
    };
    let stored = load_envelope_in_prepared_transaction(tx, key).await?;
    if !envelope_unset(stored.as_ref(), envelope)? {
        return Ok(());
    }
    tx.execute(
        COMPLETE_ENVELOPE_SQLITE,
        complete_envelope_params(key, envelope)?,
    )
    .await
    .map_err(discard_database_error)?;
    Ok(())
}

/// [`complete_message_envelope`] inside a synchronous write closure.
pub(super) fn complete_message_envelope_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    key: MessageKey,
    digest: &SemanticDigest,
    envelope: Option<&MessageEnvelope>,
) -> Result<(), IngressSubstrateError> {
    let row = tx
        .query_one(
            MESSAGE_DIGEST_SQLITE,
            crate::db_params![key.to_storage().to_string()],
        )
        .map_err(discard_database_error)?;
    check_stored_digest(row, digest)?;
    let Some(envelope) = envelope else {
        return Ok(());
    };
    let stored = load_envelope_in_write(tx, key)?;
    if !envelope_unset(stored.as_ref(), envelope)? {
        return Ok(());
    }
    tx.execute(
        COMPLETE_ENVELOPE_SQLITE,
        complete_envelope_params(key, envelope)?,
    )
    .map_err(discard_database_error)?;
    Ok(())
}

const MESSAGE_DIGEST_SQLITE: &str =
    "SELECT message_key, digest_version, digest FROM ingress_messages WHERE message_key = ?";
const COMPLETE_ENVELOPE_SQLITE: &str = "UPDATE ingress_messages SET envelope_version = ?, envelope = ? WHERE message_key = ? AND envelope IS NULL";

fn complete_envelope_params(
    key: MessageKey,
    envelope: &MessageEnvelope,
) -> Result<Vec<crate::db::Value>, IngressSubstrateError> {
    Ok(crate::db_params![
        envelope.version().to_storage(),
        serialize_envelope(envelope)?,
        key.to_storage().to_string()
    ])
}

/// The stored row must exist and carry the offered digest.
fn check_stored_digest(
    row: Option<Row>,
    digest: &SemanticDigest,
) -> Result<(), IngressSubstrateError> {
    let row = row.ok_or(IngressSubstrateError::MessageContentConflict)?;
    if &decode_stored_alias(&row)?.digest != digest {
        return Err(IngressSubstrateError::MessageContentConflict);
    }
    Ok(())
}

/// Whether the offered envelope still has to be written: `false` when the
/// stored one is identical, a conflict when it differs.
fn envelope_unset(
    stored: Option<&MessageEnvelope>,
    envelope: &MessageEnvelope,
) -> Result<bool, IngressSubstrateError> {
    let Some(stored) = stored else {
        return Ok(true);
    };
    if stored.version() == envelope.version()
        && serialize_envelope(stored)? == serialize_envelope(envelope)?
    {
        Ok(false)
    } else {
        Err(IngressSubstrateError::MessageContentConflict)
    }
}
