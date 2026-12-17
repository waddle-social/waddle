//! Per-tenant resource quotas: what a tenant's manifest `quotas` block limits
//! and the process-local bookkeeping that enforces it.
//!
//! A quota the manifest leaves unset is not enforced. Every count is the
//! tenant's own: sessions are counted under the tenant of the bound account,
//! rooms and upload storage from the tenant's own database and its own MUC
//! service, so a tenant at its limit never affects another tenant.
//!
//! Inference spend is a quota too but is enforced by
//! [`crate::server::tenant_inference_policy`].

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use kameo::actor::ActorRef;
use waddle_broker_core::identity::TenantId;

use crate::db::actor::{DbActor, DbExecute};
use crate::db::Value;
use crate::server::tenancy_bootstrap::TenantQuotasSpec;

/// The limits of one tenant. The default limits nothing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TenantQuotas {
    /// Most bound XMPP sessions at once.
    pub max_concurrent_connections: Option<u32>,
    /// Most rooms (channels and ad-hoc rooms, not group conversations).
    pub max_rooms: Option<u32>,
    /// Most bytes of uploaded files, including granted upload slots.
    pub max_storage_bytes: Option<u64>,
}

impl TenantQuotas {
    /// The limits a manifest's `quotas` block sets.
    pub fn from_spec(spec: Option<&TenantQuotasSpec>) -> Self {
        spec.map_or_else(Self::default, |spec| Self {
            max_concurrent_connections: spec.max_concurrent_connections,
            max_rooms: spec.max_rooms,
            max_storage_bytes: spec.max_storage_bytes,
        })
    }
}

/// A tenant already has as many sessions as its quota allows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("tenant connection quota of {limit} reached")]
pub struct ConnectionQuotaReached {
    pub limit: u32,
}

/// Bound sessions per tenant.
///
/// Sessions are always counted, whether or not the tenant has a limit, so a
/// limit a manifest reload adds applies to the sessions already open.
#[derive(Debug, Default)]
pub struct TenantConnectionLedger {
    open: Mutex<HashMap<TenantId, u32>>,
}

impl TenantConnectionLedger {
    /// Count one more session of `tenant`, unless `limit` sessions are
    /// already open. The session stays counted until the permit drops.
    pub fn admit(
        self: &Arc<Self>,
        tenant: &TenantId,
        limit: Option<u32>,
    ) -> Result<TenantConnectionPermit, ConnectionQuotaReached> {
        let mut open = self
            .open
            .lock()
            .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
        let count = open.entry(tenant.clone()).or_insert(0);
        if let Some(limit) = limit {
            if *count >= limit {
                return Err(ConnectionQuotaReached { limit });
            }
        }
        *count = count.saturating_add(1);
        Ok(TenantConnectionPermit {
            ledger: Arc::clone(self),
            tenant: tenant.clone(),
        })
    }

    /// The sessions of `tenant` that are open now.
    pub fn open_count(&self, tenant: &TenantId) -> u32 {
        self.open
            .lock()
            .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison)
            .get(tenant)
            .copied()
            .unwrap_or(0)
    }
}

/// One counted session of a tenant; dropping it frees the slot.
#[derive(Debug)]
pub struct TenantConnectionPermit {
    ledger: Arc<TenantConnectionLedger>,
    tenant: TenantId,
}

impl TenantConnectionPermit {
    /// The tenant the session is counted under.
    pub fn tenant(&self) -> &TenantId {
        &self.tenant
    }
}

impl Drop for TenantConnectionPermit {
    fn drop(&mut self) {
        let mut open = self
            .ledger
            .open
            .lock()
            .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
        if let Some(count) = open.get_mut(&self.tenant) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                open.remove(&self.tenant);
            }
        }
    }
}

/// Serializes room creation per tenant so a room count and the creation it
/// admits are one step: two creations racing at `limit - 1` rooms cannot
/// both pass.
#[derive(Debug, Default)]
pub struct TenantRoomAdmission {
    locks: Mutex<HashMap<TenantId, Arc<tokio::sync::Mutex<()>>>>,
}

impl TenantRoomAdmission {
    /// Wait for the creation slot of `tenant`; hold the guard until the room
    /// exists (or the creation failed).
    pub async fn lock(&self, tenant: &TenantId) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = {
            let mut locks = self
                .locks
                .lock()
                .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
            Arc::clone(locks.entry(tenant.clone()).or_default())
        };
        lock.lock_owned().await
    }
}

/// The `LIKE` pattern of the bare JIDs at `domain`.
fn like_account_domain(domain: &str) -> String {
    let mut pattern = String::from("%@");
    for c in domain.chars() {
        if matches!(c, '%' | '_' | '\\') {
            pattern.push('\\');
        }
        pattern.push(c);
    }
    pattern
}

/// An upload slot to record in the tenant's own database.
pub(crate) struct NewUploadSlot {
    pub id: String,
    pub requester_jid: String,
    pub filename: String,
    pub size_bytes: i64,
    pub content_type: String,
    pub expires_at: String,
}

/// Whether a requested upload slot was recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UploadSlotReservation {
    Reserved,
    /// The slot would take the tenant past its `maxStorageBytes`.
    QuotaReached,
}

/// Record `slot` in `tenant_db`, the database of the tenant that requested
/// it, unless that would take the tenant past `max_storage_bytes`.
///
/// Only slots of accounts at `account_domain`, the tenant's own, are counted:
/// a tenant that shares a database with another never counts its uploads.
///
/// The tenant's storage is the sum of its slots' sizes that hold a file
/// (`uploaded`) or may still receive one (`pending` and not yet expired): a
/// slot reserves its bytes when granted, so slots granted together cannot
/// overshoot the limit. The sum and the insert are one statement, so
/// concurrent requests cannot both pass at the margin. A slot whose expiry
/// cannot be read counts as live.
pub(crate) async fn reserve_upload_slot(
    tenant_db: &ActorRef<DbActor>,
    slot: NewUploadSlot,
    account_domain: &str,
    max_storage_bytes: Option<u64>,
) -> Result<UploadSlotReservation, String> {
    let NewUploadSlot {
        id,
        requester_jid,
        filename,
        size_bytes,
        content_type,
        expires_at,
    } = slot;
    let mut params: Vec<Value> = vec![
        id.into(),
        requester_jid.into(),
        filename.into(),
        size_bytes.into(),
        content_type.into(),
        expires_at.into(),
    ];
    let sql = match max_storage_bytes {
        None => "INSERT INTO upload_slots (id, requester_jid, filename, size_bytes, content_type, status, expires_at) VALUES (?, ?, ?, ?, ?, 'pending', ?)",
        Some(limit) => {
            params.push(like_account_domain(account_domain).into());
            params.push(size_bytes.into());
            params.push(i64::try_from(limit).unwrap_or(i64::MAX).into());
            "INSERT INTO upload_slots (id, requester_jid, filename, size_bytes, content_type, status, expires_at) \
             SELECT ?, ?, ?, ?, ?, 'pending', ? \
             WHERE (SELECT COALESCE(SUM(size_bytes), 0) FROM upload_slots \
                    WHERE requester_jid LIKE ? ESCAPE '\\' \
                      AND (status = 'uploaded' \
                           OR (status = 'pending' \
                               AND COALESCE(julianday(expires_at) > julianday('now'), 1)))) + ? <= ?"
        }
    };
    let inserted = tenant_db
        .ask(DbExecute {
            sql: sql.to_owned(),
            params,
        })
        .await
        .map_err(|error| error.to_string())?;
    Ok(if inserted == 0 {
        UploadSlotReservation::QuotaReached
    } else {
        UploadSlotReservation::Reserved
    })
}

/// Why a tenant's rooms could not be admitted or counted.
#[derive(Debug, thiserror::Error)]
pub(crate) enum RoomQuotaError {
    /// The tenant already has as many rooms as its `maxRooms` allows.
    #[error("tenant room quota of {limit} reached")]
    Reached { limit: u32 },
    /// The count could not be established; the creation is refused.
    #[error("could not count the tenant's rooms: {0}")]
    Unavailable(String),
}

/// Refuse a new room of `tenant` when it already has `maxRooms` rooms.
///
/// The rooms of a tenant are the channels of its own catalog (its own
/// database) and the live rooms of its own MUC service that the catalog does
/// not hold, the ad-hoc ones; group conversations and the dedicated rooms of
/// calendar events are neither. A tenant
/// without a limit is not counted. Hold the tenant's
/// [`TenantRoomAdmission`] guard from this check until the room exists.
pub(crate) async fn ensure_room_quota(
    app_state: &crate::server::AppState,
    tenant: &crate::server::tenant_routing::ResolvedTenant,
) -> Result<(), RoomQuotaError> {
    let Some(limit) = tenant.quotas.max_rooms else {
        return Ok(());
    };
    let unavailable = |reason: String| RoomQuotaError::Unavailable(reason);
    let runtime = app_state
        .tenant_runtime(&tenant.tenant_id)
        .ok_or_else(|| unavailable(format!("no runtime for tenant {}", tenant.tenant_id)))?;
    let catalog = crate::server::xmpp_channels::list_xmpp_channel_kinds(
        runtime.db.global_actor().clone(),
        &app_state.tenant_resolver.tenant_key(tenant),
    )
    .await
    .map_err(unavailable)?;
    let live = waddle_xmpp::muc::RoomRegistry::wrap(runtime.room_registry.clone())
        .list_rooms()
        .await
        .map_err(|error| unavailable(error.to_string()))?;

    let catalog_ids: std::collections::HashSet<&str> =
        catalog.iter().map(|(id, _)| id.as_str()).collect();
    let channels = catalog.iter().filter(|(_, uncounted)| !uncounted).count();
    let ad_hoc = live
        .iter()
        .filter(|room| room.domain().as_str() == tenant.muc_domain.as_str())
        .filter(|room| {
            room.node()
                .is_none_or(|node| !catalog_ids.contains(node.as_str()))
        })
        .count();
    if u64::try_from(channels + ad_hoc).unwrap_or(u64::MAX) >= u64::from(limit) {
        return Err(RoomQuotaError::Reached { limit });
    }
    Ok(())
}

/// Admit the creation of a room of `tenant`: the creation slot, held until
/// the room exists, when the tenant has a `maxRooms` and it is not reached.
/// A tenant without the limit is not serialized (`Ok(None)`).
pub(crate) async fn admit_room_creation(
    app_state: &crate::server::AppState,
    tenant: &crate::server::tenant_routing::ResolvedTenant,
) -> Result<Option<tokio::sync::OwnedMutexGuard<()>>, RoomQuotaError> {
    if tenant.quotas.max_rooms.is_none() {
        return Ok(None);
    }
    let admission = app_state
        .tenant_room_admission
        .lock(&tenant.tenant_id)
        .await;
    ensure_room_quota(app_state, tenant).await?;
    Ok(Some(admission))
}
