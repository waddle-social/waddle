use crate::ingress_uow::DeliveryEffectRepository;
use crate::ingress_uow::EffectDeliveryBinding;
use crate::ingress_uow::EffectDescendantRepository;
use jid::BareJid;
use uuid::Uuid;
use waddle_extensions::{
    ConfiguredRoomObserver, DisplayText, ObservationFailure, ObservationSkip, RoomMessageSource,
    RoomObservationOutcome, RoomObservationScope, RoomObservationSubscription,
};
use waddle_xmpp::ingress::MessageKey;
use waddle_xmpp::ownership::NodeIdentity;

use crate::db::Row;
use crate::ingress_uow::{IngressUowError, IngressUowTransaction};

use super::sources::{active_subscription, load_source, locked, terminal_receipt};
use super::{ObservationError, ObservationWork};

pub(super) const LEASE_MS: i64 = 180_000;
pub(super) const MAX_ATTEMPTS: u32 = 20;

pub(super) fn retry_delay_ms(attempt: u32) -> i64 {
    (1_000_i64.saturating_mul(1_i64 << attempt.saturating_sub(1).min(6))).min(60_000)
}

pub(super) fn eligible_for_claim(
    status: &str,
    due_at_ms: i64,
    lease_until_ms: Option<i64>,
    now_ms: i64,
) -> bool {
    match status {
        "pending" => due_at_ms <= now_ms,
        "leased" | "started" => lease_until_ms.is_some_and(|until| until <= now_ms),
        _ => false,
    }
}

pub(super) fn decode_work(
    row: &Row,
    subscription: &RoomObservationSubscription,
    lease: Uuid,
    owner: NodeIdentity,
) -> Result<ObservationWork, ObservationError> {
    let id: String = row.get(0)?;
    let message_key: String = row.get(1)?;
    let source_json: String = row.get(2)?;
    let body: String = row.get(3)?;
    let attempt: i64 = row.get(4)?;
    Ok(ObservationWork {
        id: Uuid::parse_str(&id).map_err(|_| ObservationError::Codec)?,
        lease,
        owner,
        message_key: MessageKey::from_storage(
            Uuid::parse_str(&message_key).map_err(|_| ObservationError::Codec)?,
        ),
        subscription: subscription.clone(),
        source: serde_json::from_str(&source_json)?,
        body: DisplayText::try_new(body).map_err(|_| ObservationError::Codec)?,
        attempt: u32::try_from(attempt).map_err(|_| ObservationError::Codec)?,
    })
}

pub(super) async fn claim(
    tx: &mut IngressUowTransaction<'_>,
    subscription: &RoomObservationSubscription,
    now_ms: i64,
) -> Result<Option<ObservationWork>, ObservationError> {
    let owner = current_owner(tx).await?;
    let generation = i64::try_from(subscription.generation.get())
        .map_err(|_| ObservationError::GenerationOutOfRange)?;
    // Query candidates without a row lock, then lock the source before the
    // work row. The per-room actor applies the configured concurrency cap;
    // distinct source jobs may have independent active leases.
    let mut rows = tx.transaction_mut().query(
        "SELECT id, source_key, message_key FROM extension_room_observation_work WHERE plugin_id = ? AND generation = ? AND identity = ? AND room_jid = ? AND ((status = 'pending' AND due_at_ms <= ?) OR (status IN ('leased', 'started') AND lease_until_ms <= ?)) ORDER BY due_at_ms, id LIMIT 32",
        crate::db_params![subscription.plugin.as_str(), generation, subscription.identity.as_str(), subscription.room.to_string(), now_ms, now_ms],
    ).await?;
    let mut candidates = Vec::new();
    while let Some(row) = rows.next().await? {
        let id: String = row.get(0)?;
        let source_key: String = row.get(1)?;
        let message_key: String = row.get(2)?;
        candidates.push((id, source_key, message_key));
    }
    drop(rows);
    let mut canonical_keys = Vec::new();
    for (_, source_key, message_key) in &candidates {
        for key in [source_key, message_key] {
            canonical_keys.push(MessageKey::from_storage(
                Uuid::parse_str(key).map_err(|_| ObservationError::Codec)?,
            ));
        }
    }
    lock_canonical_keys(tx, &canonical_keys).await?;
    if !active_subscription(tx, subscription).await? {
        return Ok(None);
    }
    for (id, source_key, _) in candidates {
        let source_key = MessageKey::from_storage(
            Uuid::parse_str(&source_key).map_err(|_| ObservationError::Codec)?,
        );
        let source = load_source(tx, source_key).await?;
        let sql = locked("SELECT id, message_key, source_json, body, attempt, revision, status, due_at_ms, lease_until_ms, terminal_category FROM extension_room_observation_work WHERE id = ?");
        let mut work_rows = tx
            .transaction_mut()
            .query(&sql, crate::db_params![&id])
            .await?;
        let Some(row) = work_rows.next().await? else {
            continue;
        };
        let revision: i64 = row.get(5)?;
        let message_key: String = row.get(1)?;
        let source_json: String = row.get(2)?;
        let attempt: i64 = row.get(4)?;
        let status: String = row.get(6)?;
        let due_at_ms: i64 = row.get(7)?;
        let lease_until_ms: Option<i64> = row.get(8)?;
        let category: Option<String> = row.get(9)?;
        drop(work_rows);
        // Candidate selection is deliberately unlocked so the source can be
        // locked first. Recheck the due predicate after both locks: another
        // worker may have just leased its final attempt.
        if !eligible_for_claim(&status, due_at_ms, lease_until_ms, now_ms) {
            continue;
        }
        let source_snapshot: RoomMessageSource = serde_json::from_str(&source_json)?;
        let current = source.as_ref().is_some_and(|source| {
            !source.retracted
                && u64::try_from(revision).ok() == Some(source.source.revision.get())
                && source_snapshot == source.source
        });
        if !current {
            tx.transaction_mut().execute(
                "UPDATE extension_room_observation_work SET status = 'stale', terminal_category = 'source_changed', body = '', lease_id = NULL, lease_until_ms = NULL, settled_at_ms = ? WHERE id = ? AND status IN ('pending', 'leased', 'started')",
                crate::db_params![now_ms, &id],
            ).await?;
            let message_key = MessageKey::from_storage(
                Uuid::parse_str(&message_key).map_err(|_| ObservationError::Codec)?,
            );
            terminal_receipt(tx, subscription, message_key, "source_changed", now_ms).await?;
            continue;
        }
        if status == "started" || category.as_deref() == Some(QUARANTINE_CATEGORY) {
            quarantine_unknown_after_send(tx, subscription, &id, &message_key, now_ms).await?;
            continue;
        }
        if u32::try_from(attempt)
            .ok()
            .is_none_or(|attempt| attempt >= MAX_ATTEMPTS)
        {
            tx.transaction_mut().execute(
                "UPDATE extension_room_observation_work SET status = 'terminal', terminal_category = 'retry_exhausted', body = '', lease_id = NULL, lease_until_ms = NULL, settled_at_ms = ? WHERE id = ? AND status IN ('pending', 'leased', 'started')",
                crate::db_params![now_ms, &id],
            ).await?;
            let message_key = MessageKey::from_storage(
                Uuid::parse_str(&message_key).map_err(|_| ObservationError::Codec)?,
            );
            terminal_receipt(tx, subscription, message_key, "retry_exhausted", now_ms).await?;
            continue;
        }
        let lease = Uuid::now_v7();
        let changed = tx.transaction_mut().execute(
            "UPDATE extension_room_observation_work SET status = 'leased', lease_id = ?, lease_until_ms = ?, lease_node_id = ?, lease_node_incarnation = ?, attempt = CASE WHEN attempt < 4294967295 THEN attempt + 1 ELSE attempt END WHERE id = ? AND ((status = 'pending' AND due_at_ms <= ?) OR (status = 'leased' AND lease_until_ms <= ?))",
            crate::db_params![lease.to_string(), now_ms.saturating_add(LEASE_MS), owner.node_id.clone(), owner.node_epoch.clone(), &id, now_ms, now_ms],
        ).await?;
        if changed == 1 {
            let mut rows = tx.transaction_mut().query(
                "SELECT id, message_key, source_json, body, attempt FROM extension_room_observation_work WHERE id = ?",
                crate::db_params![&id],
            ).await?;
            let row = rows.next().await?.ok_or(ObservationError::Database)?;
            return decode_work(&row, subscription, lease, owner).map(Some);
        }
    }
    Ok(None)
}

pub(super) const QUARANTINE_CATEGORY: &str = "unknown_after_send";

async fn quarantine_unknown_after_send(
    tx: &mut IngressUowTransaction<'_>,
    subscription: &RoomObservationSubscription,
    work_id: &str,
    message_key_str: &str,
    now_ms: i64,
) -> Result<(), ObservationError> {
    tx.transaction_mut()
        .execute(
            "UPDATE extension_room_observation_work SET status = 'terminal', terminal_category = ?, body = '', lease_id = NULL, lease_until_ms = NULL, settled_at_ms = ? WHERE id = ? AND status IN ('pending', 'leased', 'started')",
            crate::db_params![QUARANTINE_CATEGORY, now_ms, work_id],
        )
        .await?;
    let message_key = MessageKey::from_storage(
        Uuid::parse_str(message_key_str).map_err(|_| ObservationError::Codec)?,
    );
    terminal_receipt(tx, subscription, message_key, QUARANTINE_CATEGORY, now_ms).await
}

pub(super) fn failure_category(failure: ObservationFailure) -> &'static str {
    match failure {
        ObservationFailure::TemporaryFailure => "temporary_failure",
        ObservationFailure::InvalidRequest => "invalid_request",
        ObservationFailure::Denied => "denied",
        ObservationFailure::UnsupportedEvent => "unsupported_event",
        ObservationFailure::RuntimeFailure => "runtime_failure",
        ObservationFailure::ResourceLimit => "resource_limit",
        ObservationFailure::DeadlineExceeded => "deadline_exceeded",
        ObservationFailure::InvalidResult => "invalid_result",
        ObservationFailure::SourceMismatch => "source_mismatch",
        _ => "unknown",
    }
}

pub(super) fn skip_category(skip: ObservationSkip) -> &'static str {
    match skip {
        ObservationSkip::MissingOriginId => "missing_origin_id",
        ObservationSkip::SubscriptionUnavailable => "subscription_unavailable",
        ObservationSkip::NoResult => "no_result",
        _ => "unknown",
    }
}

/// Canonical rows precede observer configuration, source, work, and publication
/// locks. Corrections share a root source, so lock both identities in stable order.
pub(super) async fn lock_canonical_keys(
    tx: &mut IngressUowTransaction<'_>,
    keys: &[MessageKey],
) -> Result<(), ObservationError> {
    for key in canonical_order(keys) {
        canonical_lock_outcome(EffectDescendantRepository::lock_nowait(tx, key).await)?;
    }
    Ok(())
}

/// The keys in the stable order their canonical rows are locked.
pub(super) fn canonical_order(keys: &[MessageKey]) -> Vec<MessageKey> {
    let mut keys = keys.to_vec();
    keys.sort_by_key(MessageKey::to_storage);
    keys.dedup();
    keys
}

/// A root may outlive its canonical row, so a missing row is not a refusal.
pub(super) fn canonical_lock_outcome(
    locked: Result<(), IngressUowError>,
) -> Result<(), ObservationError> {
    match locked {
        Ok(()) | Err(IngressUowError::EffectIntentMessageMissing) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

async fn current_work(
    tx: &mut IngressUowTransaction<'_>,
    work: &ObservationWork,
    expected_status: &str,
    start_at_ms: Option<i64>,
) -> Result<Option<CurrentWork>, ObservationError> {
    if current_owner(tx).await? != work.owner {
        return Ok(None);
    }
    let mut rows = tx
        .transaction_mut()
        .query(
            "SELECT source_key FROM extension_room_observation_work WHERE id = ?",
            crate::db_params![work.id.to_string()],
        )
        .await?;
    let Some(row) = rows.next().await? else {
        return Ok(None);
    };
    let source_key: String = row.get(0)?;
    drop(rows);
    let key = MessageKey::from_storage(
        Uuid::parse_str(&source_key).map_err(|_| ObservationError::Codec)?,
    );
    lock_canonical_keys(tx, &[work.message_key, key]).await?;
    if !active_subscription(tx, &work.subscription).await? {
        return Ok(None);
    }
    let Some(source) = load_source(tx, key).await? else {
        return Ok(None);
    };
    if source.retracted || source.source != work.source {
        return Ok(None);
    }
    let sql = locked("SELECT lease_id, status, source_json, attempt, message_key, generation, identity, room_jid, plugin_id, lease_until_ms, lease_node_id, lease_node_incarnation, terminal_category FROM extension_room_observation_work WHERE id = ?");
    let mut rows = tx
        .transaction_mut()
        .query(&sql, crate::db_params![work.id.to_string()])
        .await?;
    let Some(row) = rows.next().await? else {
        return Ok(None);
    };
    let lease_id: Option<String> = row.get(0)?;
    let status: String = row.get(1)?;
    let source_json: String = row.get(2)?;
    let attempt: i64 = row.get(3)?;
    let message_key: String = row.get(4)?;
    let generation: i64 = row.get(5)?;
    let identity: String = row.get(6)?;
    let room: String = row.get(7)?;
    let plugin: String = row.get(8)?;
    let expires: Option<i64> = row.get(9)?;
    let node: Option<String> = row.get(10)?;
    let incarnation: Option<String> = row.get(11)?;
    let category: Option<String> = row.get(12)?;
    drop(rows);
    if lease_id.as_deref() != Some(work.lease.to_string().as_str())
        || status != expected_status
        || start_at_ms.is_some_and(|now| expires.is_none_or(|until| until <= now))
        || plugin != work.subscription.plugin.as_str()
        || node.as_deref() != Some(work.owner.node_id.as_str())
        || incarnation.as_deref() != Some(work.owner.node_epoch.as_str())
        || serde_json::from_str::<RoomMessageSource>(&source_json)? != work.source
        || message_key != work.message_key.to_storage().to_string()
        || u64::try_from(generation).ok() != Some(work.subscription.generation.get())
        || identity != work.subscription.identity.as_str()
        || room != work.subscription.room.to_string()
    {
        return Ok(None);
    }
    Ok(Some(CurrentWork {
        source_key,
        source_json,
        attempt,
        generation,
        quarantined: category.as_deref() == Some(QUARANTINE_CATEGORY),
    }))
}

pub(super) struct CurrentWork {
    pub(super) source_key: String,
    pub(super) source_json: String,
    pub(super) attempt: i64,
    pub(super) generation: i64,
    pub(super) quarantined: bool,
}

/// A work row as read for a lease check, before it is compared with the work
/// a caller holds.
pub(super) struct CurrentRow {
    source_key: String,
    lease_id: Option<String>,
    status: String,
    source_json: String,
    attempt: i64,
    message_key: String,
    generation: i64,
    identity: String,
    room: String,
    plugin: String,
    expires: Option<i64>,
    node: Option<String>,
    incarnation: Option<String>,
    category: Option<String>,
}

impl CurrentRow {
    pub(super) fn decode(row: &Row, source_key: String) -> Result<Self, ObservationError> {
        Ok(Self {
            source_key,
            lease_id: row.get(0)?,
            status: row.get(1)?,
            source_json: row.get(2)?,
            attempt: row.get(3)?,
            message_key: row.get(4)?,
            generation: row.get(5)?,
            identity: row.get(6)?,
            room: row.get(7)?,
            plugin: row.get(8)?,
            expires: row.get(9)?,
            node: row.get(10)?,
            incarnation: row.get(11)?,
            category: row.get(12)?,
        })
    }

    /// The work when this row is exactly the leased, started or claimed work
    /// the caller holds.
    pub(super) fn accept(
        self,
        work: &ObservationWork,
        expected_status: &str,
        start_at_ms: Option<i64>,
    ) -> Result<Option<CurrentWork>, ObservationError> {
        if self.lease_id.as_deref() != Some(work.lease.to_string().as_str())
            || self.status != expected_status
            || start_at_ms.is_some_and(|now| self.expires.is_none_or(|until| until <= now))
            || self.plugin != work.subscription.plugin.as_str()
            || self.node.as_deref() != Some(work.owner.node_id.as_str())
            || self.incarnation.as_deref() != Some(work.owner.node_epoch.as_str())
            || serde_json::from_str::<RoomMessageSource>(&self.source_json)? != work.source
            || self.message_key != work.message_key.to_storage().to_string()
            || u64::try_from(self.generation).ok() != Some(work.subscription.generation.get())
            || self.identity != work.subscription.identity.as_str()
            || self.room != work.subscription.room.to_string()
        {
            return Ok(None);
        }
        Ok(Some(CurrentWork {
            source_key: self.source_key,
            source_json: self.source_json,
            attempt: self.attempt,
            generation: self.generation,
            quarantined: self.category.as_deref() == Some(QUARANTINE_CATEGORY),
        }))
    }
}

/// Retain node authority through commit, matching the UOW's other fenced
/// repositories. In single-node mode the random lease token fences processes.
async fn current_owner(
    tx: &mut IngressUowTransaction<'_>,
) -> Result<NodeIdentity, ObservationError> {
    // The transaction is only used above in clustering builds.
    let _ = tx;
    Ok(NodeIdentity::local())
}

pub(super) async fn validate_started(
    tx: &mut IngressUowTransaction<'_>,
    work: &ObservationWork,
    now_ms: i64,
) -> Result<bool, ObservationError> {
    if current_work(tx, work, "started", Some(now_ms))
        .await?
        .is_none()
    {
        return Ok(false);
    }
    let key = DeliveryEffectRepository::bind_effect(tx, work.message_key, &work.effect_key())
        .await
        .map_err(ObservationError::from)?;
    Ok(key == EffectDeliveryBinding::Bound(work.delivery_key()))
}

pub(super) async fn start(
    tx: &mut IngressUowTransaction<'_>,
    work: &ObservationWork,
    now_ms: i64,
) -> Result<bool, ObservationError> {
    if current_work(tx, work, "leased", Some(now_ms))
        .await?
        .is_none()
    {
        return Ok(false);
    }
    DeliveryEffectRepository::bind_effect(tx, work.message_key, &work.effect_key())
        .await
        .map_err(ObservationError::from)?;
    Ok(tx.transaction_mut().execute(
        "UPDATE extension_room_observation_work SET status = 'started' WHERE id = ? AND lease_id = ? AND status = 'leased' AND lease_until_ms > ?",
        crate::db_params![work.id.to_string(), work.lease.to_string(), now_ms],
    ).await? == 1)
}

pub(super) async fn finish(
    tx: &mut IngressUowTransaction<'_>,
    work: &ObservationWork,
    outcome: &RoomObservationOutcome,
    now_ms: i64,
) -> Result<bool, ObservationError> {
    let Some(CurrentWork {
        source_key,
        source_json,
        attempt,
        generation,
        quarantined,
    }) = current_work(tx, work, "started", Some(now_ms)).await?
    else {
        return Ok(false);
    };
    let (status, category, due_at_ms, usage) = match outcome {
        RoomObservationOutcome::Completed(result) => {
            for (index, payload) in result.payloads.iter().enumerate() {
                let publication_id = Uuid::now_v7();
                tx.transaction_mut().execute(
                    "INSERT INTO extension_room_publications (id, work_id, output_index, source_key, plugin_id, generation, identity, room_jid, revision, source_json, payload_json, status) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'pending') ON CONFLICT (work_id, output_index) DO NOTHING",
                    crate::db_params![publication_id.to_string(), work.id.to_string(), i64::try_from(index).map_err(|_| ObservationError::Codec)?, &source_key, work.subscription.plugin.as_str(), generation, work.subscription.identity.as_str(), work.subscription.room.to_string(), i64::try_from(work.source.revision.get()).map_err(|_| ObservationError::Codec)?, &source_json, serde_json::to_string(payload)?],
                ).await?;
                // An already persisted output owns its original approved payload
                // and publication identity, including during upgraded recovery.
                let mut rows = tx.transaction_mut().query(
                    "SELECT id FROM extension_room_publications WHERE work_id = ? AND output_index = ?",
                    crate::db_params![work.id.to_string(), i64::try_from(index).map_err(|_| ObservationError::Codec)?],
                ).await?;
                let id: String = rows
                    .next()
                    .await?
                    .ok_or(ObservationError::Database)?
                    .get(0)?;
                drop(rows);
                let publication_id = Uuid::parse_str(&id).map_err(|_| ObservationError::Codec)?;
                EffectDescendantRepository::attach(
                    tx,
                    work.message_key,
                    &work.effect_key(),
                    publication_id,
                )
                .await
                .map_err(ObservationError::from)?;
            }
            (
                "completed",
                "completed",
                now_ms,
                result
                    .usage
                    .as_ref()
                    .map(serde_json::to_string)
                    .transpose()?,
            )
        }
        // Any row already marked quarantined settles immediately without re-dispatch.
        RoomObservationOutcome::NotInvoked
        | RoomObservationOutcome::PermanentFailure(_)
        | RoomObservationOutcome::NotApplicable(_)
            if quarantined =>
        {
            ("terminal", QUARANTINE_CATEGORY, now_ms, None)
        }
        RoomObservationOutcome::NotInvoked
            if u32::try_from(attempt)
                .ok()
                .is_some_and(|n| n < MAX_ATTEMPTS) =>
        {
            (
                "pending",
                "not_invoked",
                now_ms.saturating_add(retry_delay_ms(
                    u32::try_from(attempt).map_err(|_| ObservationError::Codec)?,
                )),
                None,
            )
        }
        RoomObservationOutcome::NotInvoked => ("terminal", "retry_exhausted", now_ms, None),
        // An error after runtime entry leaves provider/guest side effects unknown.
        // Quarantine immediately as terminal `unknown_after_send` and never re-dispatch.
        RoomObservationOutcome::UnresolvedFailure(_) => {
            ("terminal", QUARANTINE_CATEGORY, now_ms, None)
        }
        RoomObservationOutcome::PermanentFailure(failure) => {
            ("terminal", failure_category(*failure), now_ms, None)
        }
        RoomObservationOutcome::NotApplicable(skip) => {
            ("terminal", skip_category(*skip), now_ms, None)
        }
        _ => return Ok(false),
    };
    // Retention measures settled history from this commit; a retry stays
    // active and therefore carries no settlement time.
    let settled_at_ms = (status != "pending").then_some(now_ms);
    tx.transaction_mut().execute(
        "UPDATE extension_room_observation_work SET status = ?, terminal_category = ?, due_at_ms = ?, body = CASE WHEN ? = 'pending' THEN body ELSE '' END, lease_id = NULL, lease_until_ms = NULL, usage_json = ?, settled_at_ms = ? WHERE id = ? AND lease_id = ? AND status = 'started'",
        crate::db_params![status, category, due_at_ms, status, usage, settled_at_ms, work.id.to_string(), work.lease.to_string()],
    ).await?;
    if status != "pending" {
        terminal_receipt(tx, &work.subscription, work.message_key, category, now_ms).await?;
    }
    Ok(true)
}

/// The rooms of the tenant whose MUC service is `muc_domain` where `observer`
/// has work or a publication due. A room of another tenant is never due, even
/// when the observer's scope names it.
pub(super) async fn due_rooms(
    tx: &mut IngressUowTransaction<'_>,
    muc_domain: &jid::DomainPart,
    observer: &ConfiguredRoomObserver,
    after: Option<&BareJid>,
    now_ms: i64,
    limit: u32,
) -> Result<Vec<BareJid>, ObservationError> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    match &observer.scope {
        RoomObservationScope::Rooms(configured) => {
            let mut configured = configured.clone();
            configured.sort_by_key(ToString::to_string);
            configured.dedup();
            let mut rooms = Vec::new();
            for room in configured
                .iter()
                .filter(|room| after.is_none_or(|cursor| room.to_string() > cursor.to_string()))
                .filter(|room| room.domain().as_str() == muc_domain.as_str())
            {
                if room_due(tx, observer, room, now_ms).await? {
                    rooms.push(room.clone());
                    if rooms.len() >= limit as usize {
                        return Ok(rooms);
                    }
                }
            }
            if rooms.is_empty() && after.is_some() {
                for room in configured
                    .iter()
                    .filter(|room| room.domain().as_str() == muc_domain.as_str())
                {
                    if room_due(tx, observer, room, now_ms).await? {
                        rooms.push(room.clone());
                        if rooms.len() >= limit as usize {
                            break;
                        }
                    }
                }
            }
            Ok(rooms)
        }
        RoomObservationScope::AllHostedRooms => {
            let rooms = all_rooms_page(tx, muc_domain, observer, after, now_ms, limit).await?;
            if rooms.is_empty() && after.is_some() {
                all_rooms_page(tx, muc_domain, observer, None, now_ms, limit).await
            } else {
                Ok(rooms)
            }
        }
        _ => Ok(Vec::new()),
    }
}

async fn room_due(
    tx: &mut IngressUowTransaction<'_>,
    observer: &ConfiguredRoomObserver,
    room: &BareJid,
    now_ms: i64,
) -> Result<bool, ObservationError> {
    let subscription = RoomObservationSubscription {
        plugin: observer.plugin.clone(),
        generation: observer.generation,
        identity: observer.identity.clone(),
        room: room.clone(),
    };
    if !active_subscription(tx, &subscription).await? {
        return Ok(false);
    }
    let generation = i64::try_from(observer.generation.get())
        .map_err(|_| ObservationError::GenerationOutOfRange)?;
    let mut rows = tx.transaction_mut().query(
        "SELECT 1 FROM extension_room_observation_work WHERE plugin_id = ? AND generation = ? AND identity = ? AND room_jid = ? AND ((status = 'pending' AND due_at_ms <= ?) OR (status IN ('leased', 'started') AND lease_until_ms <= ?)) LIMIT 1",
        crate::db_params![observer.plugin.as_str(), generation, observer.identity.as_str(), room.to_string(), now_ms, now_ms],
    ).await?;
    if rows.next().await?.is_some() {
        return Ok(true);
    }
    drop(rows);
    let mut rows = tx.transaction_mut().query(
        "SELECT 1 FROM extension_room_publications WHERE plugin_id = ? AND generation = ? AND identity = ? AND room_jid = ? AND status = 'pending' LIMIT 1",
        crate::db_params![observer.plugin.as_str(), generation, observer.identity.as_str(), room.to_string()],
    ).await?;
    Ok(rows.next().await?.is_some())
}

async fn all_rooms_page(
    tx: &mut IngressUowTransaction<'_>,
    muc_domain: &jid::DomainPart,
    observer: &ConfiguredRoomObserver,
    after: Option<&BareJid>,
    now_ms: i64,
    limit: u32,
) -> Result<Vec<BareJid>, ObservationError> {
    let generation = i64::try_from(observer.generation.get())
        .map_err(|_| ObservationError::GenerationOutOfRange)?;
    let cursor = after.map(ToString::to_string).unwrap_or_default();
    let mut rows = tx.transaction_mut().query(
        "SELECT room_jid FROM extension_room_observation_work WHERE plugin_id = ? AND generation = ? AND identity = ? AND substr(room_jid, instr(room_jid, '@') + 1) = ? AND room_jid > ? AND ((status = 'pending' AND due_at_ms <= ?) OR (status IN ('leased', 'started') AND lease_until_ms <= ?)) UNION SELECT room_jid FROM extension_room_publications WHERE plugin_id = ? AND generation = ? AND identity = ? AND substr(room_jid, instr(room_jid, '@') + 1) = ? AND room_jid > ? AND status = 'pending' ORDER BY room_jid LIMIT ?",
        crate::db_params![observer.plugin.as_str(), generation, observer.identity.as_str(), muc_domain.as_str(), &cursor, now_ms, now_ms, observer.plugin.as_str(), generation, observer.identity.as_str(), muc_domain.as_str(), &cursor, i64::from(limit)],
    ).await?;
    let mut rooms = Vec::new();
    while let Some(row) = rows.next().await? {
        let value: String = row.get(0)?;
        let room: BareJid = value.parse().map_err(|_| ObservationError::Codec)?;
        rooms.push(room);
    }
    drop(rows);
    // The configured scope covers every hosted room, but still prove that
    // this exact generation remains active before returning scheduler hints.
    if let Some(room) = rooms.first() {
        let subscription = RoomObservationSubscription {
            plugin: observer.plugin.clone(),
            generation: observer.generation,
            identity: observer.identity.clone(),
            room: room.clone(),
        };
        if !active_subscription(tx, &subscription).await? {
            return Ok(Vec::new());
        }
    }
    Ok(rooms)
}
