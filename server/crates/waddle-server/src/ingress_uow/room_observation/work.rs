use jid::BareJid;
use uuid::Uuid;
use waddle_extensions::{
    ConfiguredRoomObserver, DisplayText, ObservationFailure, ObservationSkip, RoomMessageSource,
    RoomObservationScope, RoomObservationSubscription,
};
use waddle_xmpp::ingress::MessageKey;
use waddle_xmpp::ownership::NodeIdentity;

use crate::db::Row;
use crate::ingress_uow::{IngressUowError, IngressUowTransaction};

use super::sources::active_subscription;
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

pub(super) const QUARANTINE_CATEGORY: &str = "unknown_after_send";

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
