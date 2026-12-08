use uuid::Uuid;
use waddle_extensions::{ExtensionPayload, RoomMessageSource, RoomObservationSubscription};
use waddle_xmpp::ingress::MessageKey;

use crate::db::{Row, Value};
use crate::ingress_uow::{EffectDescendantRepository, IngressUowTransaction};

use super::sources::{active_subscription, load_source};
use super::{ObservationError, RoomPublication};

struct StoredPublication {
    id: Uuid,
    source_key: MessageKey,
    subscription: RoomObservationSubscription,
    source: RoomMessageSource,
    payload: ExtensionPayload,
    status: String,
}

fn decode_publication(
    row: &Row,
    subscription: &RoomObservationSubscription,
) -> Result<StoredPublication, ObservationError> {
    let id: String = row.get(0)?;
    let source_key: String = row.get(1)?;
    let plugin: String = row.get(2)?;
    let generation: i64 = row.get(3)?;
    let identity: String = row.get(4)?;
    let room: String = row.get(5)?;
    let revision: i64 = row.get(6)?;
    let source_json: String = row.get(7)?;
    let payload_json: String = row.get(8)?;
    let status: String = row.get(9)?;
    let source: RoomMessageSource = serde_json::from_str(&source_json)?;
    if plugin != subscription.plugin.as_str()
        || u64::try_from(generation).ok() != Some(subscription.generation.get())
        || identity != subscription.identity.as_str()
        || room != subscription.room.to_string()
        || u64::try_from(revision).ok() != Some(source.revision.get())
    {
        return Err(ObservationError::PublicationConflict);
    }
    Ok(StoredPublication {
        id: Uuid::parse_str(&id).map_err(|_| ObservationError::Codec)?,
        source_key: MessageKey::from_storage(
            Uuid::parse_str(&source_key).map_err(|_| ObservationError::Codec)?,
        ),
        subscription: subscription.clone(),
        source,
        payload: serde_json::from_str(&payload_json)?,
        status,
    })
}

fn current(stored: &StoredPublication, source: &super::sources::StoredSource) -> bool {
    stored.status == "pending"
        && !source.retracted
        && source.key == stored.source_key
        && source.source == stored.source
}

const LOAD_LOCKED_SQL: &str = "SELECT id, source_key, plugin_id, generation, identity, room_jid, revision, source_json, payload_json, status FROM extension_room_publications WHERE id = ?";

fn publication_params(id: &Uuid) -> Vec<Value> {
    crate::db_params![id.to_string()]
}

async fn load_locked(
    tx: &mut IngressUowTransaction<'_>,
    id: &Uuid,
    subscription: &RoomObservationSubscription,
) -> Result<Option<StoredPublication>, ObservationError> {
    let mut rows = tx
        .transaction_mut()
        .query(LOAD_LOCKED_SQL, publication_params(id))
        .await?;
    rows.next()
        .await?
        .as_ref()
        .map(|row| decode_publication(row, subscription))
        .transpose()
}

pub(super) async fn publication(
    tx: &mut IngressUowTransaction<'_>,
    subscription: &RoomObservationSubscription,
    now_ms: i64,
) -> Result<Option<RoomPublication>, ObservationError> {
    let generation = i64::try_from(subscription.generation.get())
        .map_err(|_| ObservationError::GenerationOutOfRange)?;
    let mut rows = tx.transaction_mut().query(
        "SELECT p.id, p.source_key, w.message_key FROM extension_room_publications p LEFT JOIN extension_room_observation_work w ON w.id = p.work_id WHERE p.plugin_id = ? AND p.generation = ? AND p.identity = ? AND p.room_jid = ? AND p.status = 'pending' ORDER BY p.id LIMIT 32",
        crate::db_params![subscription.plugin.as_str(), generation, subscription.identity.as_str(), subscription.room.to_string()],
    ).await?;
    let mut candidates = Vec::new();
    while let Some(row) = rows.next().await? {
        let id: String = row.get(0)?;
        let source_key: String = row.get(1)?;
        let message_key: Option<String> = row.get(2)?;
        candidates.push((id, source_key, message_key));
    }
    drop(rows);
    let mut keys = Vec::new();
    for (_, source, message) in &candidates {
        for key in std::iter::once(source).chain(message.iter()) {
            keys.push(MessageKey::from_storage(
                Uuid::parse_str(key).map_err(|_| ObservationError::Codec)?,
            ));
        }
    }
    super::work::lock_canonical_keys(tx, &keys).await?;
    for (id, _, _) in &candidates {
        EffectDescendantRepository::lock_all_nowait(
            tx,
            Uuid::parse_str(id).map_err(|_| ObservationError::Codec)?,
        )
        .await
        .map_err(ObservationError::from)?;
    }
    if !active_subscription(tx, subscription).await? {
        return Ok(None);
    }
    for (id, source_key, _) in candidates {
        let id = Uuid::parse_str(&id).map_err(|_| ObservationError::Codec)?;
        let source_key = MessageKey::from_storage(
            Uuid::parse_str(&source_key).map_err(|_| ObservationError::Codec)?,
        );
        let Some(source) = load_source(tx, source_key).await? else {
            continue;
        };
        let Some(stored) = load_locked(tx, &id, subscription).await? else {
            continue;
        };
        if !current(&stored, &source) {
            tx.transaction_mut().execute(
                "UPDATE extension_room_publications SET status = 'stale', settled_at_ms = ? WHERE id = ? AND status = 'pending'",
                crate::db_params![now_ms, id.to_string()],
            ).await?;
            let now =
                chrono::DateTime::from_timestamp_millis(now_ms).ok_or(ObservationError::Codec)?;
            EffectDescendantRepository::settle_all(tx, id, now)
                .await
                .map_err(ObservationError::from)?;
            continue;
        }
        return Ok(Some(RoomPublication {
            id: stored.id,
            subscription: stored.subscription,
            source: stored.source,
            payload: stored.payload,
        }));
    }
    Ok(None)
}

const PUBLICATION_SOURCE_SQL: &str =
    "SELECT source_key FROM extension_room_publications WHERE id = ?";

const MARK_PUBLISHED_SQL: &str = "UPDATE extension_room_publications SET status = 'published', settled_at_ms = ? WHERE id = ? AND status = 'pending'";

/// The source key of the stored publication row, if there is one.
fn stored_source_key(row: Option<Row>) -> Result<Option<MessageKey>, ObservationError> {
    let Some(row) = row else {
        return Ok(None);
    };
    let source_key: String = row.get(0)?;
    Ok(Some(MessageKey::from_storage(
        Uuid::parse_str(&source_key).map_err(|_| ObservationError::Codec)?,
    )))
}

/// The publication is still the pending result of the current source.
fn publication_asserted(
    stored: &StoredPublication,
    source: &super::sources::StoredSource,
    publication: &RoomPublication,
) -> bool {
    current(stored, source)
        && stored.source == publication.source
        && stored.payload == publication.payload
}

fn settled_at(now_ms: i64) -> Result<chrono::DateTime<chrono::Utc>, ObservationError> {
    chrono::DateTime::from_timestamp_millis(now_ms).ok_or(ObservationError::Codec)
}

#[cfg(any(test, feature = "test-support"))]
pub(super) async fn assert_publication(
    tx: &mut IngressUowTransaction<'_>,
    publication: &RoomPublication,
) -> Result<bool, ObservationError> {
    let mut rows = tx
        .transaction_mut()
        .query(PUBLICATION_SOURCE_SQL, publication_params(&publication.id))
        .await?;
    let Some(key) = stored_source_key(rows.next().await?)? else {
        return Ok(false);
    };
    drop(rows);
    super::work::lock_canonical_keys(tx, &[key]).await?;
    EffectDescendantRepository::lock_all_nowait(tx, publication.id)
        .await
        .map_err(ObservationError::from)?;
    if !active_subscription(tx, &publication.subscription).await? {
        return Ok(false);
    }
    let Some(source) = load_source(tx, key).await? else {
        return Ok(false);
    };
    let Some(stored) = load_locked(tx, &publication.id, &publication.subscription).await? else {
        return Ok(false);
    };
    Ok(publication_asserted(&stored, &source, publication))
}

/// Must be called in the same ingress transaction that archives the result,
/// after `assert_publication` has held the config/source/publication locks.
#[cfg(any(test, feature = "test-support"))]
pub(super) async fn mark_published(
    tx: &mut IngressUowTransaction<'_>,
    id: &Uuid,
    now_ms: i64,
) -> Result<bool, ObservationError> {
    EffectDescendantRepository::lock_all_nowait(tx, *id)
        .await
        .map_err(ObservationError::from)?;
    let changed = tx
        .transaction_mut()
        .execute(
            MARK_PUBLISHED_SQL,
            crate::db_params![now_ms, id.to_string()],
        )
        .await?;
    if changed == 1 {
        EffectDescendantRepository::settle_all(tx, *id, settled_at(now_ms)?)
            .await
            .map_err(ObservationError::from)?;
    }
    Ok(changed == 1)
}

/// The synchronous twins run as writer closures.
mod in_write {
    use super::{
        current, decode_publication, publication_asserted, publication_params, settled_at,
        stored_source_key, ObservationError, RoomObservationSubscription, RoomPublication,
        StoredPublication, LOAD_LOCKED_SQL, MARK_PUBLISHED_SQL, PUBLICATION_SOURCE_SQL,
    };
    use crate::db::WriteTransaction;
    use crate::ingress_uow::room_observation::sources_write::{
        active_subscription_in_write, load_source_in_write, lock_canonical_keys_in_write,
    };
    use crate::ingress_uow::EffectDescendantRepository;
    use uuid::Uuid;
    use waddle_xmpp::ingress::MessageKey;

    const PENDING_PUBLICATIONS_SQL: &str = "SELECT p.id, p.source_key, w.message_key FROM extension_room_publications p LEFT JOIN extension_room_observation_work w ON w.id = p.work_id WHERE p.plugin_id = ? AND p.generation = ? AND p.identity = ? AND p.room_jid = ? AND p.status = 'pending' ORDER BY p.id LIMIT 32";

    const STALE_PUBLICATION_SQL: &str = "UPDATE extension_room_publications SET status = 'stale', settled_at_ms = ? WHERE id = ? AND status = 'pending'";

    /// A pending publication row, read without a lock.
    struct Candidate {
        id: Uuid,
        source_key: MessageKey,
        /// The canonical key of the work the publication came from, if that
        /// work row still exists.
        message_key: Option<MessageKey>,
    }

    fn parse_key(value: &str) -> Result<MessageKey, ObservationError> {
        Ok(MessageKey::from_storage(
            Uuid::parse_str(value).map_err(|_| ObservationError::Codec)?,
        ))
    }

    fn pending_candidates(
        tx: &mut WriteTransaction<'_, '_>,
        subscription: &RoomObservationSubscription,
    ) -> Result<Vec<Candidate>, ObservationError> {
        let generation = i64::try_from(subscription.generation.get())
            .map_err(|_| ObservationError::GenerationOutOfRange)?;
        let mut rows = tx.query(
            PENDING_PUBLICATIONS_SQL,
            crate::db_params![
                subscription.plugin.as_str(),
                generation,
                subscription.identity.as_str(),
                subscription.room.to_string()
            ],
        )?;
        let mut raw = Vec::new();
        while let Some(row) = rows.next_row() {
            let id: String = row.get(0)?;
            let source_key: String = row.get(1)?;
            let message_key: Option<String> = row.get(2)?;
            raw.push((id, source_key, message_key));
        }
        // Every key is decoded before the first lock is taken.
        let mut candidates = Vec::new();
        for (id, source_key, message_key) in raw {
            let source_key = parse_key(&source_key)?;
            let message_key = message_key.as_deref().map(parse_key).transpose()?;
            let id = Uuid::parse_str(&id).map_err(|_| ObservationError::Codec)?;
            candidates.push(Candidate {
                id,
                source_key,
                message_key,
            });
        }
        Ok(candidates)
    }

    /// Settle a pending publication whose source moved on.
    fn stale_publication_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        id: Uuid,
        now_ms: i64,
    ) -> Result<(), ObservationError> {
        tx.execute(
            STALE_PUBLICATION_SQL,
            crate::db_params![now_ms, id.to_string()],
        )?;
        let now = settled_at(now_ms)?;
        EffectDescendantRepository::settle_all_raw_in_write(tx, id, now)?;
        Ok(())
    }

    /// [`super::publication`] inside a synchronous write closure.
    pub(in crate::ingress_uow::room_observation) fn publication_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        subscription: &RoomObservationSubscription,
        now_ms: i64,
    ) -> Result<Option<RoomPublication>, ObservationError> {
        let candidates = pending_candidates(tx, subscription)?;
        let keys: Vec<MessageKey> = candidates
            .iter()
            .flat_map(|candidate| {
                std::iter::once(candidate.source_key).chain(candidate.message_key)
            })
            .collect();
        lock_canonical_keys_in_write(tx, &keys)?;
        for candidate in &candidates {
            EffectDescendantRepository::lock_all_nowait_in_write(tx, candidate.id)?;
        }
        if !active_subscription_in_write(tx, subscription)? {
            return Ok(None);
        }
        for candidate in candidates {
            let Some(source) = load_source_in_write(tx, candidate.source_key)? else {
                continue;
            };
            let Some(stored) = load_locked_in_write(tx, &candidate.id, subscription)? else {
                continue;
            };
            if current(&stored, &source) {
                return Ok(Some(RoomPublication {
                    id: stored.id,
                    subscription: stored.subscription,
                    source: stored.source,
                    payload: stored.payload,
                }));
            }
            stale_publication_in_write(tx, candidate.id, now_ms)?;
        }
        Ok(None)
    }

    fn load_locked_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        id: &Uuid,
        subscription: &RoomObservationSubscription,
    ) -> Result<Option<StoredPublication>, ObservationError> {
        tx.query_one(LOAD_LOCKED_SQL, publication_params(id))?
            .as_ref()
            .map(|row| decode_publication(row, subscription))
            .transpose()
    }

    /// [`assert_publication`] inside a synchronous write closure.
    pub(in crate::ingress_uow::room_observation) fn assert_publication_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        publication: &RoomPublication,
    ) -> Result<bool, ObservationError> {
        let row = tx.query_one(PUBLICATION_SOURCE_SQL, publication_params(&publication.id))?;
        let Some(key) = stored_source_key(row)? else {
            return Ok(false);
        };
        lock_canonical_keys_in_write(tx, &[key])?;
        EffectDescendantRepository::lock_all_nowait_in_write(tx, publication.id)?;
        if !active_subscription_in_write(tx, &publication.subscription)? {
            return Ok(false);
        }
        let Some(source) = load_source_in_write(tx, key)? else {
            return Ok(false);
        };
        let Some(stored) = load_locked_in_write(tx, &publication.id, &publication.subscription)?
        else {
            return Ok(false);
        };
        Ok(publication_asserted(&stored, &source, publication))
    }

    /// [`mark_published`] inside a synchronous write closure.
    pub(in crate::ingress_uow::room_observation) fn mark_published_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        id: &Uuid,
        now_ms: i64,
    ) -> Result<bool, ObservationError> {
        EffectDescendantRepository::lock_all_nowait_in_write(tx, *id)?;
        let changed = tx.execute(
            MARK_PUBLISHED_SQL,
            crate::db_params![now_ms, id.to_string()],
        )?;
        if changed == 1 {
            EffectDescendantRepository::settle_all_raw_in_write(tx, *id, settled_at(now_ms)?)?;
        }
        Ok(changed == 1)
    }
}

pub(super) use in_write::{
    assert_publication_in_write, mark_published_in_write, publication_in_write,
};
