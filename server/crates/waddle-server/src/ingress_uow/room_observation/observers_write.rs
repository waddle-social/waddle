//! Reconciling a tenant's configured observers as one synchronous writer
//! closure. It issues the statements of the awaited reconciliation in the
//! same order and refuses the same way.

use std::collections::HashSet;

use jid::DomainPart;
use uuid::Uuid;
use waddle_extensions::{
    ConfiguredRoomObserver, ObservationGeneration, PluginId, RoomObservationSubscription,
    Sha256Digest,
};
use waddle_xmpp::ingress::MessageKey;

use crate::db::{Row, WriteTransaction};

use super::sources::canonical_scope;
use super::sources_write::{
    assert_source_locks_in_write, load_source_in_write, prelock_sources_in_write,
    settle_publications_in_write, terminal_receipt_in_write,
};
use super::ObservationError;

const LIVE_GENERATION_ROOTS_SQL: &str = "SELECT source_key FROM extension_room_observation_work WHERE plugin_id = ? AND generation < ? AND status IN ('pending', 'leased', 'started') UNION SELECT source_key FROM extension_room_publications WHERE plugin_id = ? AND generation < ? AND status = 'pending' ORDER BY source_key";

const INSERT_OBSERVER_SQL: &str = "INSERT INTO extension_room_observers (muc_domain, plugin_id, generation, identity, scope_json, max_concurrent) VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT (muc_domain, plugin_id) DO NOTHING";

const LOAD_OBSERVER_SQL: &str = "SELECT generation, identity, scope_json, max_concurrent FROM extension_room_observers WHERE muc_domain = ? AND plugin_id = ?";

const UPDATE_OBSERVER_SQL: &str = "UPDATE extension_room_observers SET generation = ?, identity = ?, scope_json = ?, max_concurrent = ? WHERE muc_domain = ? AND plugin_id = ? AND generation < ?";

const GENERATION_PENDING_SQL: &str = "SELECT generation, identity, room_jid, message_key FROM extension_room_observation_work WHERE source_key = ? AND plugin_id = ? AND generation < ? AND status IN ('pending', 'leased', 'started')";

const STALE_GENERATION_WORK_SQL: &str = "UPDATE extension_room_observation_work SET status = 'stale', terminal_category = 'generation_changed', body = '', lease_id = NULL, lease_until_ms = NULL, settled_at_ms = ? WHERE source_key = ? AND plugin_id = ? AND generation < ? AND status IN ('pending', 'leased', 'started')";

const STALE_GENERATION_PUBLICATIONS_SQL: &str = "UPDATE extension_room_publications SET status = 'stale', settled_at_ms = ? WHERE source_key = ? AND plugin_id = ? AND generation < ? AND status = 'pending' RETURNING id";

fn generation_of(observer: &ConfiguredRoomObserver) -> Result<i64, ObservationError> {
    i64::try_from(observer.generation.get()).map_err(|_| ObservationError::GenerationOutOfRange)
}

/// The sources whose work an older generation of `plugin` still holds, in the
/// rooms of the tenant whose MUC service is `muc_domain`. Another tenant's
/// observer of the same plugin keeps its own generations.
fn live_generation_roots_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    muc_domain: &DomainPart,
    plugin: &PluginId,
    generation: i64,
) -> Result<Vec<MessageKey>, ObservationError> {
    let mut rows = tx.query(
        LIVE_GENERATION_ROOTS_SQL,
        crate::db_params![plugin.as_str(), generation, plugin.as_str(), generation],
    )?;
    let mut keys = Vec::new();
    while let Some(row) = rows.next_row() {
        let key: String = row.get(0)?;
        keys.push(MessageKey::from_storage(
            Uuid::parse_str(&key).map_err(|_| ObservationError::Codec)?,
        ));
    }
    // A source belongs to the one room it was captured in, so the tenant of
    // that room decides whether this generation change is its own.
    let mut roots = Vec::new();
    for key in keys {
        if load_source_in_write(tx, key)?
            .is_some_and(|source| source.source.room.domain().as_str() == muc_domain.as_str())
        {
            roots.push(key);
        }
    }
    Ok(roots)
}

/// A pending work row of a source, as the older generation it belongs to.
struct StaledWork {
    generation: i64,
    identity: String,
    room: String,
    message_key: String,
}

impl StaledWork {
    fn decode(row: &Row) -> Result<Self, ObservationError> {
        Ok(Self {
            generation: row.get(0)?,
            identity: row.get(1)?,
            room: row.get(2)?,
            message_key: row.get(3)?,
        })
    }

    fn into_parts(
        self,
        plugin: &PluginId,
    ) -> Result<(RoomObservationSubscription, MessageKey), ObservationError> {
        let subscription = RoomObservationSubscription {
            plugin: plugin.clone(),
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

/// Settle one source's work and publications of generations older than
/// `generation`.
fn stale_root_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    key: MessageKey,
    plugin: &PluginId,
    generation: i64,
    now_ms: i64,
) -> Result<(), ObservationError> {
    let source_key = key.to_storage().to_string();
    let mut rows = tx.query(
        GENERATION_PENDING_SQL,
        crate::db_params![&source_key, plugin.as_str(), generation],
    )?;
    let mut pending = Vec::new();
    while let Some(row) = rows.next_row() {
        pending.push(StaledWork::decode(&row)?);
    }
    tx.execute(
        STALE_GENERATION_WORK_SQL,
        crate::db_params![now_ms, &source_key, plugin.as_str(), generation],
    )?;
    let publications = tx.query(
        STALE_GENERATION_PUBLICATIONS_SQL,
        crate::db_params![now_ms, &source_key, plugin.as_str(), generation],
    )?;
    settle_publications_in_write(tx, publications, now_ms)?;
    for work in pending {
        let (subscription, message_key) = work.into_parts(plugin)?;
        terminal_receipt_in_write(tx, &subscription, message_key, "generation_changed", now_ms)?;
    }
    Ok(())
}

fn stale_generation_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    muc_domain: &DomainPart,
    plugin: &PluginId,
    generation: i64,
    now_ms: i64,
    locked_keys: &[MessageKey],
) -> Result<(), ObservationError> {
    for key in live_generation_roots_in_write(tx, muc_domain, plugin, generation)? {
        if load_source_in_write(tx, key)?.is_none() {
            continue;
        }
        assert_source_locks_in_write(tx, key, locked_keys)?;
        stale_root_in_write(tx, key, plugin, generation, now_ms)?;
    }
    Ok(())
}

/// How the stored observer row compares with the configured one.
enum Reconciliation {
    /// The stored generation is the configured one or newer.
    Keep,
    /// The configured generation replaces the stored one.
    Replace,
}

/// An observer row as stored, to compare with the configured observer.
struct StoredObserver {
    generation: i64,
    identity: String,
    scope: String,
    concurrency: i64,
}

impl StoredObserver {
    fn decode(row: &Row) -> Result<Self, ObservationError> {
        Ok(Self {
            generation: row.get(0)?,
            identity: row.get(1)?,
            scope: row.get(2)?,
            concurrency: row.get(3)?,
        })
    }

    fn reconcile(
        &self,
        observer: &ConfiguredRoomObserver,
        generation: i64,
        scope_json: &str,
        max_concurrent: i64,
    ) -> Result<Reconciliation, ObservationError> {
        if self.generation > generation {
            return Ok(Reconciliation::Keep);
        }
        if self.generation < generation {
            return Ok(Reconciliation::Replace);
        }
        if self.identity != observer.identity.as_str() {
            return Err(ObservationError::IdentityConflict);
        }
        if self.scope != scope_json || self.concurrency != max_concurrent {
            return Err(ObservationError::ConfigurationConflict);
        }
        Ok(Reconciliation::Keep)
    }
}

fn reconcile_observer_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    muc_domain: &DomainPart,
    observer: &ConfiguredRoomObserver,
    now_ms: i64,
    canonical_locks: &[MessageKey],
) -> Result<(), ObservationError> {
    let generation = generation_of(observer)?;
    let scope_json = serde_json::to_string(&canonical_scope(&observer.scope))?;
    let max_concurrent = i64::from(observer.max_concurrent);
    tx.execute(
        INSERT_OBSERVER_SQL,
        crate::db_params![
            muc_domain.as_str(),
            observer.plugin.as_str(),
            generation,
            observer.identity.as_str(),
            &scope_json,
            max_concurrent
        ],
    )?;
    let row = tx
        .query_one(
            LOAD_OBSERVER_SQL,
            crate::db_params![muc_domain.as_str(), observer.plugin.as_str()],
        )?
        .ok_or(ObservationError::Database)?;
    let stored = StoredObserver::decode(&row)?;
    if let Reconciliation::Keep =
        stored.reconcile(observer, generation, &scope_json, max_concurrent)?
    {
        return Ok(());
    }
    tx.execute(
        UPDATE_OBSERVER_SQL,
        crate::db_params![
            generation,
            observer.identity.as_str(),
            &scope_json,
            max_concurrent,
            muc_domain.as_str(),
            observer.plugin.as_str(),
            generation
        ],
    )?;
    stale_generation_in_write(
        tx,
        muc_domain,
        &observer.plugin,
        generation,
        now_ms,
        canonical_locks,
    )
}

/// Reconcile the observers of the tenant whose MUC service is `muc_domain`.
/// Observers of other tenants are left as they are.
pub(super) fn sync_configured_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    muc_domain: &DomainPart,
    configured: &[ConfiguredRoomObserver],
    now_ms: i64,
) -> Result<(), ObservationError> {
    let mut roots = Vec::new();
    for observer in configured {
        let generation = generation_of(observer)?;
        roots.extend(live_generation_roots_in_write(
            tx,
            muc_domain,
            &observer.plugin,
            generation,
        )?);
    }
    let canonical_locks = prelock_sources_in_write(tx, &roots, &[])?;
    let mut seen = HashSet::new();
    for observer in configured {
        if !seen.insert(observer.plugin.clone()) {
            return Err(ObservationError::ConfigurationConflict);
        }
        reconcile_observer_in_write(tx, muc_domain, observer, now_ms, &canonical_locks)?;
    }
    Ok(())
}
