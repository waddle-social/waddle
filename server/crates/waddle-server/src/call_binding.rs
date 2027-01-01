//! Tenant-local authority for the immutable binding of a call incarnation to
//! one media provider. All writes use the caller's transaction so a start or
//! terminal transition can commit its audit event in the same unit of work.

mod relay_admissions;
pub(crate) use relay_admissions::RelayAdmission;

use std::fmt;

use jid::{BareJid, DomainPart, FullJid};
use uuid::Uuid;
pub use waddle_sfu::CallBindingId as BindingId;
use waddle_sfu::{AdminCallSite, ApiKey, CallId, CallRoomOwner, Identity, RoomSid, WebsocketUrl};

use waddle_xmpp::muc::WaitingRoomLevel;

use crate::audit_trail::{
    AuditActor, AuditService, AuditTrailError, AuditTrailStore, CallAdmin, PENDING_JOIN_MS,
};
use crate::call_teardown_outbox::CallTeardownIntentId;
use crate::call_waiting_room::{refusal, AccountStanding, AdmissionGate, WaitingRoomRefusal};
use crate::db::{Database, DatabaseError, Row, Rows, Transaction, WriteTransaction};
use crate::server::tenancy_bootstrap::TenantSfuSpec;
use crate::server::tenant_sfu::{validate_dedicated_sfu_spec, validate_sfu_endpoint};

/// The terminal advertisement fence applies equally to the first Muji
/// presence and to a successor's media admission.
pub(crate) const TERMINAL_MUJI_PENDING_SQL: &str = "SELECT 1 FROM call_teardown_outbox AS sweep \
    JOIN call_sfu_bindings AS previous ON previous.binding_id=sweep.binding_id AND previous.call_id=sweep.call_id \
    WHERE sweep.call_id=? AND sweep.action='muji_room_sweep' AND sweep.status IN ('queued','in-progress') \
      AND previous.ended_at_ms IS NOT NULL LIMIT 1";

/// Tenant-local, non-secret identity of a physical SFU endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ProviderId(Uuid);

impl ProviderId {
    pub const fn from_uuid(id: Uuid) -> Self {
        Self(id)
    }

    pub const fn as_uuid(self) -> Uuid {
        self.0
    }
}

impl fmt::Display for ProviderId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderKind {
    Shared,
    Dedicated,
}

impl ProviderKind {
    const SHARED: &str = "shared";
    const DEDICATED: &str = "dedicated";

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Shared => Self::SHARED,
            Self::Dedicated => Self::DEDICATED,
        }
    }

    pub(crate) fn parse(raw: &str) -> Result<Self, CallBindingError> {
        match raw {
            Self::SHARED => Ok(Self::Shared),
            Self::DEDICATED => Ok(Self::Dedicated),
            _ => Err(CallBindingError::InvalidRecord),
        }
    }
}

/// Configuration needed to re-open a generation which is no longer current.
/// Stores only endpoint, public API key, relay settings, credential lifetimes
/// and dedicated secret *file names*;
/// shared secrets are resolved from the deployment configuration, never SQL.
/// The descriptor's identity is its canonical endpoint with immutable kind,
/// not its credentials. A physical endpoint cannot serve as both kinds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderDescriptor {
    endpoint: WebsocketUrl,
    api_key: String,
    dedicated: Option<TenantSfuSpec>,
}

impl ProviderDescriptor {
    pub fn shared(endpoint: WebsocketUrl, api_key: &ApiKey) -> Result<Self, CallBindingError> {
        let endpoint = validated_endpoint(endpoint.as_str(), ProviderKind::Shared)?;
        let api_key = nonempty_key(api_key.as_str())?;
        Ok(Self {
            endpoint,
            api_key,
            dedicated: None,
        })
    }

    pub fn dedicated(spec: &TenantSfuSpec) -> Result<Self, CallBindingError> {
        let endpoint =
            validate_dedicated_sfu_spec(spec).map_err(|_| CallBindingError::InvalidDescriptor)?;
        let api_key = spec.api_key.trim().to_owned();
        let mut spec = spec.clone();
        spec.ws_url = endpoint.as_str().to_owned();
        spec.api_key = api_key.clone();
        spec.turn_host = spec.turn_host.trim().to_owned();
        Ok(Self {
            endpoint,
            api_key,
            dedicated: Some(spec),
        })
    }

    pub fn kind(&self) -> ProviderKind {
        if self.dedicated.is_some() {
            ProviderKind::Dedicated
        } else {
            ProviderKind::Shared
        }
    }

    pub fn endpoint(&self) -> &WebsocketUrl {
        &self.endpoint
    }

    pub fn api_key(&self) -> &str {
        &self.api_key
    }

    pub fn dedicated_spec(&self) -> Option<&TenantSfuSpec> {
        self.dedicated.as_ref()
    }
}

fn validated_endpoint(raw: &str, kind: ProviderKind) -> Result<WebsocketUrl, CallBindingError> {
    validate_sfu_endpoint(raw, kind == ProviderKind::Dedicated)
        .map_err(|_| CallBindingError::InvalidDescriptor)
}

fn nonempty_key(key: &str) -> Result<String, CallBindingError> {
    if key.trim().is_empty() {
        return Err(CallBindingError::InvalidDescriptor);
    }
    Ok(key.trim().to_owned())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderState {
    Accepting,
    Draining { deadline_ms: i64 },
    Retired,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderRecord {
    pub id: ProviderId,
    pub descriptor: ProviderDescriptor,
    pub state: ProviderState,
    pub created_at_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindingEndReason {
    Completed,
    SfuDrained,
    SfuFailed,
    Cancelled,
    TenantOwner,
    DeploymentOperator,
}

impl BindingEndReason {
    const SFU_DRAINED: &str = "sfu_drained";
    const TENANT_OWNER: &str = "tenant_owner";
    const DEPLOYMENT_OPERATOR: &str = "deployment_operator";

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::SfuDrained => Self::SFU_DRAINED,
            Self::SfuFailed => "sfu_failed",
            Self::Cancelled => "cancelled",
            Self::TenantOwner => Self::TENANT_OWNER,
            Self::DeploymentOperator => Self::DEPLOYMENT_OPERATOR,
        }
    }

    fn parse(raw: &str) -> Result<Self, CallBindingError> {
        match raw {
            "completed" => Ok(Self::Completed),
            Self::SFU_DRAINED => Ok(Self::SfuDrained),
            "sfu_failed" => Ok(Self::SfuFailed),
            "cancelled" => Ok(Self::Cancelled),
            Self::TENANT_OWNER => Ok(Self::TenantOwner),
            Self::DEPLOYMENT_OPERATOR => Ok(Self::DeploymentOperator),
            _ => Err(CallBindingError::InvalidRecord),
        }
    }

    pub(crate) fn admin_end(self) -> Option<AdminEnd> {
        match self {
            Self::TenantOwner => Some(AdminEnd::TenantOwner),
            Self::DeploymentOperator => Some(AdminEnd::DeploymentOperator),
            Self::Completed | Self::SfuDrained | Self::SfuFailed | Self::Cancelled => None,
        }
    }
}

/// Only the role is disclosed in participant notices, never the actor's identity.
#[derive(Clone, Copy, Debug)]
pub(crate) enum AdminEnd {
    TenantOwner,
    DeploymentOperator,
}

pub(crate) enum TerminationCause {
    SfuDrained,
    Admin(CallAdmin),
}

impl TerminationCause {
    pub(crate) fn admin_site(&self) -> AdminCallSite {
        match self {
            Self::SfuDrained => AdminCallSite::SfuDrain,
            Self::Admin(CallAdmin::TenantOwner(_)) => AdminCallSite::OwnerEndCall,
            Self::Admin(CallAdmin::DeploymentOperator(_)) => AdminCallSite::OperatorEndCall,
        }
    }

    pub(crate) fn into_audit_actor(self) -> AuditActor {
        match self {
            Self::SfuDrained => AuditActor::Service(AuditService::SfuDrain),
            Self::Admin(actor) => actor.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BindingEnd {
    pub ended_at_ms: i64,
    pub reason: BindingEndReason,
}

/// One durable call incarnation. Reusing a room name creates a new `id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallBinding {
    pub id: BindingId,
    pub call_id: CallId,
    pub provider_id: ProviderId,
    pub started_at_ms: i64,
    pub end: Option<BindingEnd>,
    /// A durable forced-drain fence. The room cannot be opened by another
    /// incarnation until the provider's termination has been confirmed.
    pub termination_requested_at_ms: Option<i64>,
    /// Provider room incarnation observed from an authenticated participant
    /// carrying evidence of this exact durable binding.
    pub observed_room_sid: Option<RoomSid>,
    /// Advances strictly per accepted admission, even when two requests
    /// share the same wall-clock millisecond. Fences a late absence probe
    /// against a newer admission of the same durable incarnation.
    pub last_admitted_at_ms: i64,
}

impl CallBinding {
    /// Whether the admission that started the call is still its only one:
    /// every later one, a committed token publication included, moves the
    /// marker past the start time.
    pub(crate) fn only_started(&self) -> bool {
        self.last_admitted_at_ms == self.started_at_ms
    }
}

/// Who waits for a moderator before entering a call (#3336).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallWaitingRoom {
    /// A 1:1 call belongs to no room, so it has no level.
    NotARoomCall,
    /// The call's room has no catalog row, so nobody has set or been given a
    /// level: its creator has not configured it yet (XEP-0045 §10.1.1), so
    /// nobody else may enter, or it was destroyed. An admission gate lets
    /// only the room's moderators in.
    RoomNotOnRecord,
    /// The room's level, or a moderator's raise of it for this call when
    /// that is higher.
    Level(WaitingRoomLevel),
}

/// What became of a moderator's raise.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitingRoomRaise {
    Raised,
    /// The call is at that level already; nothing was written.
    AlreadyThere,
    /// The level is below the one in force; nothing was written.
    Below,
    /// The call ended, or is ending.
    CallEnded,
    /// The call's room has no level to raise
    /// ([`CallWaitingRoom::RoomNotOnRecord`]).
    RoomNotOnRecord,
}

#[derive(Debug, thiserror::Error)]
pub enum CallBindingError {
    #[error(transparent)]
    WaitingRoom(#[from] WaitingRoomRefusal),
    #[error(transparent)]
    Database(#[from] DatabaseError),
    #[error("invalid SFU generation descriptor")]
    InvalidDescriptor,
    #[error("the same SFU endpoint cannot change between shared and dedicated")]
    ProviderKindConflict,
    #[error("invalid durable call binding or SFU generation record")]
    InvalidRecord,
    #[error("invalid durable termination actor")]
    TerminationActor(#[from] serde_json::Error),
    #[error("invalid durable admin-end recipient snapshot")]
    AdminEndRecipients(#[source] serde_json::Error),
    #[error(transparent)]
    Audit(#[from] AuditTrailError),
    #[error("invalid call binding timestamp or drain deadline")]
    InvalidTime,
    #[error("no SFU is accepting new calls for this tenant")]
    NoAcceptingProvider,
    #[error("the call's SFU has reached its drain deadline")]
    DrainDeadlineReached,
    #[error("the call's SFU termination is in progress")]
    TerminationInProgress,
    #[error("the previous call's terminal room cleanup is still pending")]
    TerminalCleanupPending,
    #[error("a moderator removed this account from this call")]
    ParticipantRemoved,
    #[error("a moderator locked this call")]
    CallLocked,
    #[error("the audit trail cannot name a participant")]
    UnresolvedParticipant,
    #[error("the tenant already has {limit} calls in progress")]
    RoomLimit { limit: u32 },
}

/// Tenant-local durable store. Select this handle through the call's owning
/// tenant, not the participant's tenant. State transitions take the same
/// caller-owned write transaction as any associated audit writes.
#[derive(Clone)]
pub struct CallBindingStore {
    db: Database,
}

/// Exclusive durable reservation for one bounded provider operation. The
/// token is compared in the completion transaction; a stale worker cannot
/// clear a newer reservation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProviderOperationClaim {
    token: Uuid,
    attempt: i64,
}

/// The exact durable work item that owns the provider reservation.
#[derive(Clone, Copy)]
pub(crate) enum ProviderOperationKey<'a> {
    Drain,
    Teardown {
        intent_id: &'a CallTeardownIntentId,
        identity: Option<&'a Identity>,
    },
}

impl ProviderOperationKey<'_> {
    fn as_db_value(&self) -> &str {
        match self {
            Self::Drain => "drain",
            Self::Teardown { intent_id, .. } => intent_id.as_str(),
        }
    }

    fn participant_identity(&self) -> Option<String> {
        match self {
            Self::Drain => None,
            Self::Teardown { identity, .. } => identity.map(Identity::as_livekit_identity),
        }
    }
}

/// A timed-out request is not proof that the provider stopped executing it.
/// Reclamation is delayed beyond the 60-second admin JWT lifetime and the
/// 10-second RPC budget, with additional clock/settlement margin. The token
/// itself remains until a retried operation reaches a definitive outcome.
/// LiveKit's API has no remote operation CAS; this is a conservative
/// bounded-settlement contract, not proof of a remote cancellation.
pub(crate) const PROVIDER_SETTLEMENT_MS: i64 = 120_000;

const PROVIDER_COLUMNS: &str = "provider_id, kind, ws_url, api_key, api_secret_file, webhook_secret_file, turn_host, turn_tls_port, turn_udp_port, turn_shared_secret_file, state, created_at_ms, drain_deadline_ms, token_ttl_seconds, turn_ttl_seconds, webhook_api_key";
const BINDING_COLUMNS: &str = "binding_id, call_id, provider_id, started_at_ms, ended_at_ms, end_reason, termination_requested_at_ms, observed_room_sid, last_admitted_at_ms";

impl CallBindingStore {
    pub fn new(db: Database) -> Self {
        Self { db }
    }

    /// Replace the accepting provider, or disable new calls with `None`.
    /// Existing bindings continue to name their original provider. Repeated
    /// reloads do not extend an already established drain deadline. Rotated
    /// credentials on the same endpoint keep the provider ID unchanged.
    pub fn select_provider(
        tx: &mut WriteTransaction<'_, '_>,
        descriptor: Option<&ProviderDescriptor>,
        now_ms: i64,
        drain_deadline_ms: i64,
    ) -> Result<Option<ProviderRecord>, CallBindingError> {
        if now_ms < 0 || drain_deadline_ms < now_ms {
            return Err(CallBindingError::InvalidTime);
        }
        let Some(descriptor) = descriptor else {
            tx.execute(
                "UPDATE call_sfu_providers SET state='draining', drain_deadline_ms=MAX(?, created_at_ms) WHERE state='accepting'",
                crate::db_params![drain_deadline_ms],
            )?;
            return Ok(None);
        };
        let existing = first_provider(tx.query(
            &format!("SELECT {PROVIDER_COLUMNS} FROM call_sfu_providers WHERE ws_url=?"),
            crate::db_params![descriptor.endpoint().as_str()],
        )?)?;
        if existing
            .as_ref()
            .is_some_and(|provider| provider.descriptor.kind() != descriptor.kind())
        {
            return Err(CallBindingError::ProviderKindConflict);
        }
        let (id, created_at_ms) = existing.as_ref().map_or_else(
            || (ProviderId(Uuid::new_v4()), now_ms),
            |provider| (provider.id, provider.created_at_ms),
        );
        tx.execute(
            "UPDATE call_sfu_providers SET state='draining', drain_deadline_ms=MAX(?, created_at_ms) WHERE state='accepting' AND provider_id<>?",
            crate::db_params![drain_deadline_ms, id.to_string()],
        )?;

        let spec = descriptor.dedicated_spec();
        let api_secret_file = spec.map(|spec| spec.api_secret_file.as_str());
        let webhook_api_key = spec.and_then(|spec| spec.webhook_api_key.as_deref());
        let webhook_secret_file = spec.and_then(|spec| spec.webhook_secret_file.as_deref());
        let turn_host = spec.map(|spec| spec.turn_host.as_str());
        let turn_tls_port = spec.and_then(|spec| spec.turn_tls_port).map(i64::from);
        let turn_udp_port = spec.and_then(|spec| spec.turn_udp_port).map(i64::from);
        let turn_shared_secret_file = spec.map(|spec| spec.turn_shared_secret_file.as_str());
        let token_ttl_seconds = spec.and_then(|spec| spec.token_ttl_seconds).map(i64::from);
        let turn_ttl_seconds = spec.and_then(|spec| spec.turn_ttl_seconds).map(i64::from);
        if existing.is_some() {
            tx.execute(
                "UPDATE call_sfu_providers SET api_key=?, api_secret_file=?, webhook_secret_file=?, turn_host=?, turn_tls_port=?, turn_udp_port=?, turn_shared_secret_file=?, token_ttl_seconds=?, turn_ttl_seconds=?, webhook_api_key=?, state='accepting', drain_deadline_ms=NULL WHERE provider_id=?",
                crate::db_params![descriptor.api_key(), api_secret_file, webhook_secret_file, turn_host, turn_tls_port, turn_udp_port, turn_shared_secret_file, token_ttl_seconds, turn_ttl_seconds, webhook_api_key, id.to_string()],
            )?;
        } else {
            tx.execute(
                "INSERT INTO call_sfu_providers (provider_id, kind, ws_url, api_key, api_secret_file, webhook_secret_file, turn_host, turn_tls_port, turn_udp_port, turn_shared_secret_file, token_ttl_seconds, turn_ttl_seconds, webhook_api_key, state, created_at_ms) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'accepting', ?)",
                crate::db_params![id.to_string(), descriptor.kind().as_str(), descriptor.endpoint().as_str(), descriptor.api_key(), api_secret_file, webhook_secret_file, turn_host, turn_tls_port, turn_udp_port, turn_shared_secret_file, token_ttl_seconds, turn_ttl_seconds, webhook_api_key, created_at_ms],
            )?;
        }
        Ok(Some(ProviderRecord {
            id,
            descriptor: descriptor.clone(),
            state: ProviderState::Accepting,
            created_at_ms,
        }))
    }

    /// Bind an authorized start, or return its active incumbent. The caller
    /// must not invoke this from a pre-authorization provider preparation.
    pub fn bind(
        tx: &mut WriteTransaction<'_, '_>,
        call_id: &CallId,
        now_ms: i64,
    ) -> Result<CallBinding, CallBindingError> {
        Self::bind_for_participants(tx, call_id, now_ms, &[], None, None)
    }

    /// `room_limit` is the most calls the owning tenant may have in progress
    /// (its calls quota). It is counted here, in the transaction that writes
    /// the binding, because the tenant's database is the only state every
    /// replica shares: simultaneous starts cannot exceed it. An incumbent is
    /// not a new call and is never refused by it.
    pub(crate) fn bind_for_participants(
        tx: &mut WriteTransaction<'_, '_>,
        call_id: &CallId,
        now_ms: i64,
        identities: &[Identity],
        room_limit: Option<u32>,
        gate: Option<(AdmissionGate, &DomainPart)>,
    ) -> Result<CallBinding, CallBindingError> {
        if let Some(existing) =
            Self::admit_existing_for_participants(tx, call_id, now_ms, identities, gate)?
        {
            return Ok(existing);
        }
        // Terminal MUC cleanup is owed atomically with the previous end.
        // Keep the room name reserved until actor cleanup completes so a
        // successor cannot admit occupants between the worker's durable
        // no-successor check and its ClearMujiPresence actor operation.
        let mut pending_cleanup = tx.query(
            TERMINAL_MUJI_PENDING_SQL,
            crate::db_params![call_id.as_str()],
        )?;
        if pending_cleanup.next_row().is_some() {
            return Err(CallBindingError::TerminalCleanupPending);
        }
        let provider = first_provider(tx.query(
            &format!("SELECT {PROVIDER_COLUMNS} FROM call_sfu_providers WHERE state='accepting'"),
            (),
        )?)?
        .ok_or(CallBindingError::NoAcceptingProvider)?;
        if let Some(limit) = room_limit {
            if Self::room_slots_taken(tx, now_ms)? >= u64::from(limit) {
                return Err(CallBindingError::RoomLimit { limit });
            }
        }
        let id = BindingId::from_uuid(Uuid::new_v4());
        tx.execute(
            "INSERT INTO call_sfu_bindings (binding_id, call_id, provider_id, started_at_ms, last_admitted_at_ms) VALUES (?, ?, ?, ?, ?)",
            crate::db_params![id.to_string(), call_id.as_str(), provider.id.to_string(), now_ms, now_ms],
        )?;
        let binding = CallBinding {
            id,
            call_id: call_id.clone(),
            provider_id: provider.id,
            started_at_ms: now_ms,
            end: None,
            termination_requested_at_ms: None,
            observed_room_sid: None,
            last_admitted_at_ms: now_ms,
        };
        if let Some((gate, tenant)) = gate {
            gate.check(tx, &binding, tenant, identities, false)?;
        }
        Ok(binding)
    }

    /// The live calls that count against the tenant's room limit: those whose
    /// room was seen on the SFU, and those admitted to recently enough that
    /// somebody may still be on the way in. An older unjoined call stays live
    /// and joinable without a slot.
    pub(crate) fn room_slots_taken(
        tx: &mut WriteTransaction<'_, '_>,
        now_ms: i64,
    ) -> Result<u64, CallBindingError> {
        let pending_since = now_ms.saturating_sub(PENDING_JOIN_MS);
        let mut counted = tx.query(
            "SELECT COUNT(*) FROM call_sfu_bindings WHERE ended_at_ms IS NULL AND (observed_room_sid IS NOT NULL OR last_admitted_at_ms > ?)",
            crate::db_params![pending_since],
        )?;
        let count = counted
            .next_row()
            .ok_or(CallBindingError::InvalidRecord)?
            .get::<i64>(0)?;
        u64::try_from(count).map_err(|_| CallBindingError::InvalidRecord)
    }

    /// Admit only an existing incumbent in this write transaction. This
    /// is also used when tenant policy refuses new calls; it cannot race a
    /// terminal transition into accidentally starting another incarnation.
    pub fn admit_existing(
        tx: &mut WriteTransaction<'_, '_>,
        call_id: &CallId,
        now_ms: i64,
    ) -> Result<Option<CallBinding>, CallBindingError> {
        Self::admit_existing_for_participants(tx, call_id, now_ms, &[], None)
    }

    /// Resource changes, stream resumption and provider restarts do not
    /// change the account to which a moderator's decision applies.
    pub(crate) fn removed(
        tx: &mut WriteTransaction<'_, '_>,
        binding_id: BindingId,
        identity: &Identity,
    ) -> Result<bool, DatabaseError> {
        let mut rows = tx.query(
            "SELECT 1 FROM call_admission WHERE binding_id=? AND account=? AND decision='removed'",
            crate::db_params![binding_id.to_string(), identity.as_jid().to_bare().as_str()],
        )?;
        Ok(rows.next_row().is_some())
    }

    pub(crate) async fn locked(&self, binding: BindingId) -> Result<bool, CallBindingError> {
        let mut rows = self
            .db
            .guard()
            .await?
            .query(LOCKED_SQL, crate::db_params![binding.to_string()])
            .await?;
        Ok(rows.next_row().is_some())
    }

    pub(crate) fn locked_in(
        tx: &mut WriteTransaction<'_, '_>,
        binding: BindingId,
    ) -> Result<bool, CallBindingError> {
        Ok(tx
            .query(LOCKED_SQL, crate::db_params![binding.to_string()])?
            .next_row()
            .is_some())
    }

    pub(crate) fn live_binding_in(
        tx: &mut WriteTransaction<'_, '_>,
        call: &CallId,
    ) -> Result<Option<CallBinding>, CallBindingError> {
        Ok(
            first_binding(tx.query(&active_binding_sql(), crate::db_params![call.as_str()])?)?
                .filter(|binding| binding.termination_requested_at_ms.is_none()),
        )
    }

    /// The waiting-room level in force for `binding`, a call of the tenant
    /// at `tenant`, as the admission transaction `tx` sees it. A level
    /// that cannot be read is an error, never a lower one.
    pub fn waiting_room(
        tx: &mut WriteTransaction<'_, '_>,
        binding: &CallBinding,
        tenant: &DomainPart,
    ) -> Result<CallWaitingRoom, CallBindingError> {
        let Some(params) = waiting_room_params(binding, tenant) else {
            return Ok(CallWaitingRoom::NotARoomCall);
        };
        decode_waiting_room(tx.query(WAITING_ROOM_SQL, params)?)
    }

    /// Whether a device outside the call may show a marker for it. A held
    /// person is refused with the error its request to join would get.
    pub(crate) async fn check_marker(
        &self,
        call: CallId,
        room: BareJid,
        tenant: DomainPart,
        device: Identity,
        standing: AccountStanding,
    ) -> Result<(), CallBindingError> {
        self.db
            .write(move |tx| {
                let binding = Self::live_binding_in(tx, &call)?;
                let level = match &binding {
                    Some(binding) => Self::waiting_room(tx, binding, &tenant)?,
                    None => {
                        let params = crate::db_params![
                            tenant.as_str(),
                            waddle_xmpp::parse_managed_room_jid(&room),
                        ];
                        decode_waiting_room(tx.query(ROOM_WAITING_ROOM_SQL, params)?)?
                    }
                };
                let binding = binding.map(|binding| binding.id);
                let account = device.as_jid().to_bare();
                let Some(held) =
                    refusal(tx, level, binding, &account, standing, binding.is_some())?
                else {
                    return Ok(());
                };
                if let Some(binding) = binding {
                    if Self::removed(tx, binding, &device)? {
                        return Err(CallBindingError::ParticipantRemoved);
                    }
                    if Self::locked_out(tx, binding, &device)? {
                        return Err(CallBindingError::CallLocked);
                    }
                }
                Err(held.into())
            })
            .await
    }

    /// [`Self::waiting_room`] outside a transaction.
    pub(crate) async fn read_waiting_room(
        &self,
        binding: &CallBinding,
        tenant: &DomainPart,
    ) -> Result<CallWaitingRoom, CallBindingError> {
        let Some(params) = waiting_room_params(binding, tenant) else {
            return Ok(CallWaitingRoom::NotARoomCall);
        };
        decode_waiting_room(
            self.db
                .guard()
                .await?
                .query(WAITING_ROOM_SQL, params)
                .await?,
        )
    }

    /// Store `level` as the raise of a live call. Returns whether it was
    /// stored: an ended or ending call and a higher raise are left alone.
    pub(crate) fn store_waiting_room_raise(
        tx: &mut WriteTransaction<'_, '_>,
        binding: BindingId,
        level: WaitingRoomLevel,
    ) -> Result<bool, DatabaseError> {
        Ok(tx.execute(
            "UPDATE call_sfu_bindings SET waiting_room_raise=? WHERE binding_id=? \
             AND ended_at_ms IS NULL AND termination_requested_at_ms IS NULL \
             AND (waiting_room_raise IS NULL OR waiting_room_raise <> 'everyone')",
            crate::db_params![level.as_str(), binding.to_string()],
        )? == 1)
    }

    /// A locked call admits only the accounts on its reconnect list.
    pub(crate) fn locked_out(
        tx: &mut WriteTransaction<'_, '_>,
        binding_id: BindingId,
        identity: &Identity,
    ) -> Result<bool, DatabaseError> {
        let mut rows = tx.query(
            "SELECT 1 FROM call_admission AS lock WHERE lock.binding_id=?1 AND lock.account='' \
             AND lock.decision='locked' AND NOT EXISTS (SELECT 1 FROM call_admission AS listed \
             WHERE listed.binding_id=?1 AND listed.account=?2 AND listed.decision='admitted')",
            crate::db_params![binding_id.to_string(), identity.as_jid().to_bare().as_str()],
        )?;
        Ok(rows.next_row().is_some())
    }

    /// Put a room moderator on the reconnect list of the room's locked
    /// call. An unlocked call needs no entry and a removal is kept.
    pub(crate) fn admit_moderator(
        tx: &mut WriteTransaction<'_, '_>,
        call_id: &CallId,
        moderator: &Identity,
    ) -> Result<(), DatabaseError> {
        tx.execute(
            "INSERT INTO call_admission (binding_id, account, decision) \
             SELECT lock.binding_id, ?, 'admitted' FROM call_admission AS lock \
             JOIN call_sfu_bindings AS binding ON binding.binding_id=lock.binding_id \
             WHERE binding.call_id=? AND binding.ended_at_ms IS NULL \
             AND lock.account='' AND lock.decision='locked' \
             ON CONFLICT(binding_id, account) DO NOTHING",
            crate::db_params![moderator.as_jid().to_bare().as_str(), call_id.as_str()],
        )?;
        Ok(())
    }

    /// The empty account is reserved for the binding's lock. Keep
    /// removal decisions across unlocks and never overwrite them when
    /// multiple devices hold seats for the same account. `present` is
    /// who the SFU reports in the room: the audit trail can lag it.
    pub(crate) fn change_lock(
        tx: &mut WriteTransaction<'_, '_>,
        binding: &CallBinding,
        locked: bool,
        now_ms: i64,
        present: &[Identity],
    ) -> Result<bool, CallBindingError> {
        let id = binding.id.to_string();
        let changed = tx.execute(
            if locked {
                "INSERT INTO call_admission (binding_id, account, decision) VALUES (?, '', 'locked') \
                 ON CONFLICT(binding_id, account) DO NOTHING"
            } else {
                "DELETE FROM call_admission WHERE binding_id=? AND account='' AND decision='locked'"
            },
            crate::db_params![id.as_str()],
        )?;
        if changed == 0 {
            return Ok(false);
        }
        if locked {
            let seated = AuditTrailStore::seat_holders(tx, binding, now_ms)?;
            for participant in seated.iter().chain(present) {
                tx.execute(
                    "INSERT INTO call_admission (binding_id, account, decision) VALUES (?, ?, 'admitted') \
                     ON CONFLICT(binding_id, account) DO NOTHING",
                    crate::db_params![id.as_str(), participant.as_jid().to_bare().as_str()],
                )?;
            }
        } else {
            tx.execute(
                "DELETE FROM call_admission WHERE binding_id=? AND decision='admitted'",
                crate::db_params![id.as_str()],
            )?;
        }
        Ok(true)
    }

    /// A participant-scoped reservation excludes only identities affected by
    /// that provider request. Unknown/room-wide scopes still exclude all
    /// admission; terminal transitions are fenced separately by any token.
    pub(crate) fn admit_existing_for_participants(
        tx: &mut WriteTransaction<'_, '_>,
        call_id: &CallId,
        now_ms: i64,
        identities: &[Identity],
        gate: Option<(AdmissionGate, &DomainPart)>,
    ) -> Result<Option<CallBinding>, CallBindingError> {
        if now_ms < 0 {
            return Err(CallBindingError::InvalidTime);
        }
        let Some(existing) =
            first_binding(tx.query(&active_binding_sql(), crate::db_params![call_id.as_str()])?)?
        else {
            return Ok(None);
        };
        // Shared by initial, exact/rejoin, and final token publication.
        // The tenant writer serializes these checks with host actions.
        // Removal takes precedence over permission to reconnect.
        for identity in identities {
            if Self::removed(tx, existing.id, identity)? {
                return Err(CallBindingError::ParticipantRemoved);
            }
        }
        for identity in identities {
            if Self::locked_out(tx, existing.id, identity)? {
                return Err(CallBindingError::CallLocked);
            }
        }
        if let Some((gate, tenant)) = gate {
            gate.check(tx, &existing, tenant, identities, true)?;
        }
        let blocked = operation_blocks_admission(
            tx.query(
                OPERATION_IDENTITY_SQL,
                crate::db_params![existing.id.to_string()],
            )?,
            identities,
        )?;
        // A direct call can reuse its sid. Without an observed participant
        // SID, a queued removal cannot distinguish the next device session
        // from the one that hung up. Serialize reuse with its exact row.
        if matches!(
            CallRoomOwner::parse(call_id.as_str()),
            Some(CallRoomOwner::Initiator(_))
        ) {
            for identity in identities {
                let mut pending = tx.query(
                    "SELECT 1 FROM call_teardown_outbox WHERE binding_id=? AND identity=? \
                     AND action='remove_participant' AND participant_sid IS NULL \
                     AND status IN ('queued','in-progress') LIMIT 1",
                    crate::db_params![existing.id.to_string(), identity.as_jid().as_str()],
                )?;
                if pending.next_row().is_some() {
                    return Err(CallBindingError::TerminationInProgress);
                }
            }
        }
        let provider = first_provider(tx.query(
            &provider_by_id_sql(),
            crate::db_params![existing.provider_id.to_string()],
        )?)?;
        let (admitted, previous) = admission_decision(existing, blocked, provider, now_ms)?;
        if tx.execute(ADMISSION_UPDATE_SQL, admission_params(&admitted, previous))? != 1 {
            return Err(CallBindingError::InvalidRecord);
        }
        Ok(Some(admitted))
    }

    /// Claim the deadline transition exactly once, checking the provider's
    /// durable state in this transaction. A reactivation that won before
    /// this CAS cancels an unclaimed deadline; reactivation after the CAS
    /// cannot undo the ending fence.
    pub fn begin_due_drain(
        tx: &mut WriteTransaction<'_, '_>,
        binding_id: BindingId,
        now_ms: i64,
    ) -> Result<bool, CallBindingError> {
        if now_ms < 0 {
            return Err(CallBindingError::InvalidTime);
        }
        Ok(tx.execute(
            "UPDATE call_sfu_bindings SET termination_requested_at_ms=MAX(?, started_at_ms), termination_cause=? WHERE binding_id=? AND ended_at_ms IS NULL AND termination_requested_at_ms IS NULL AND provider_id IN (SELECT provider_id FROM call_sfu_providers WHERE state='draining' AND drain_deadline_ms<=?)",
            crate::db_params![now_ms, BindingEndReason::SfuDrained.as_str(), binding_id.to_string(), now_ms],
        )? == 1)
    }

    /// Fence one live binding, or every live binding in this tenant database.
    /// The first termination request fixes the cause, actor, and direct notice recipients.
    pub(crate) fn request_admin_termination(
        tx: &mut WriteTransaction<'_, '_>,
        binding: Option<BindingId>,
        actor: &CallAdmin,
        now_ms: i64,
    ) -> Result<u64, CallBindingError> {
        if now_ms < 0 {
            return Err(CallBindingError::InvalidTime);
        }
        let id = binding.map(|id| id.to_string());
        let bindings = all_bindings(tx.query(
            &format!(
                "SELECT {BINDING_COLUMNS} FROM call_sfu_bindings
                      WHERE ended_at_ms IS NULL AND termination_requested_at_ms IS NULL
                            AND (? IS NULL OR binding_id=?)"
            ),
            crate::db_params![id.clone(), id],
        )?)?;
        let (reason, actor) = match actor {
            CallAdmin::TenantOwner(owner) => {
                (BindingEndReason::TenantOwner, serde_json::to_string(owner)?)
            }
            CallAdmin::DeploymentOperator(id) => (
                BindingEndReason::DeploymentOperator,
                serde_json::to_string(id)?,
            ),
        };
        let mut requested = 0;
        for binding in bindings {
            let recipients = if matches!(
                CallRoomOwner::parse(binding.call_id.as_str()),
                Some(CallRoomOwner::Initiator(_))
            ) {
                let devices = AuditTrailStore::active_devices(tx, &binding)?;
                Some(
                    serde_json::to_string(&devices)
                        .map_err(CallBindingError::AdminEndRecipients)?,
                )
            } else {
                None
            };
            requested += tx.execute(
                "UPDATE call_sfu_bindings
                 SET termination_requested_at_ms=MAX(?, started_at_ms), termination_cause=?,
                     termination_actor_json=?, owner_end_recipients_json=?
                 WHERE binding_id=? AND ended_at_ms IS NULL AND termination_requested_at_ms IS NULL",
                crate::db_params![now_ms, reason.as_str(), actor.as_str(), recipients, binding.id.to_string()],
            )?;
        }
        Ok(requested)
    }

    pub(crate) fn admin_end_devices(
        tx: &mut WriteTransaction<'_, '_>,
        binding: BindingId,
    ) -> Result<Vec<Identity>, CallBindingError> {
        let row = tx
            .query_one(
                "SELECT owner_end_recipients_json FROM call_sfu_bindings
             WHERE binding_id=? AND owner_end_recipients_json IS NOT NULL",
                crate::db_params![binding.to_string()],
            )?
            .ok_or(CallBindingError::InvalidRecord)?;
        let devices: Vec<FullJid> = serde_json::from_str(&row.get::<String>(0)?)
            .map_err(CallBindingError::AdminEndRecipients)?;
        Ok(devices.into_iter().map(Identity::from_jid).collect())
    }

    pub(crate) fn termination_cause(
        tx: &mut WriteTransaction<'_, '_>,
        binding: BindingId,
    ) -> Result<TerminationCause, CallBindingError> {
        let row = tx.query_one(
            "SELECT termination_cause, termination_actor_json FROM call_sfu_bindings WHERE binding_id=? AND termination_requested_at_ms IS NOT NULL",
            crate::db_params![binding.to_string()],
        )?
        .ok_or(CallBindingError::InvalidRecord)?;
        match (
            BindingEndReason::parse(&row.get::<String>(0)?)?,
            row.get::<Option<String>>(1)?,
        ) {
            (BindingEndReason::SfuDrained, None) => Ok(TerminationCause::SfuDrained),
            (BindingEndReason::TenantOwner, Some(actor)) => Ok(TerminationCause::Admin(
                CallAdmin::TenantOwner(serde_json::from_str(&actor)?),
            )),
            (BindingEndReason::DeploymentOperator, Some(actor)) => Ok(TerminationCause::Admin(
                CallAdmin::DeploymentOperator(serde_json::from_str(&actor)?),
            )),
            _ => Err(CallBindingError::InvalidRecord),
        }
    }

    /// Reserve an exact active binding before any destructive provider I/O.
    /// No terminal transition may pass an outstanding token. Only admission
    /// scoped to disjoint identities may pass a participant operation.
    /// A retry replaces the token only after its durable settlement deadline.
    pub(crate) fn claim_provider_operation(
        tx: &mut WriteTransaction<'_, '_>,
        binding_id: BindingId,
        key: ProviderOperationKey<'_>,
        now_ms: i64,
    ) -> Result<Option<ProviderOperationClaim>, CallBindingError> {
        if now_ms < 0 {
            return Err(CallBindingError::InvalidTime);
        }
        let forced = matches!(key, ProviderOperationKey::Drain);
        if let ProviderOperationKey::Teardown { intent_id, .. } = key {
            // The durable job is the authority for ordinary provider work.
            // A terminal/missing job must never claim a new provider operation
            // or keep an abandoned removal marker eligible.
            let mut jobs = tx.query(
                "SELECT 1 FROM call_teardown_outbox j JOIN call_sfu_bindings b ON b.binding_id=j.binding_id AND b.call_id=j.call_id WHERE j.intent_id=? AND j.binding_id=? AND j.status IN ('queued','in-progress') AND j.identity IS ? AND j.action IN ('remove_participant','retire_displaced_participant','recheck_muc_authorization','delete_room')",
                crate::db_params![intent_id.as_str(), binding_id.to_string(), key.participant_identity()],
            )?;
            if jobs.next_row().is_none() {
                return Ok(None);
            }
        }
        // Ordinary work may reclaim only its own abandoned reservation.
        // A forced drain may take over settled ordinary work because the
        // irreversible ending transition refuses further ordinary work.
        let mut rows = tx.query(
            "SELECT provider_operation_attempt FROM call_sfu_bindings WHERE binding_id=? AND ended_at_ms IS NULL AND provider_retry_after_ms<=? AND (termination_requested_at_ms IS NOT NULL)=? AND (provider_operation_token IS NULL OR provider_operation_key=? OR ?=1)",
            crate::db_params![binding_id.to_string(), now_ms, i64::from(forced), key.as_db_value(), i64::from(forced)],
        )?;
        let Some(row) = rows.next_row() else {
            return Ok(None);
        };
        let attempt = row.get::<i64>(0)?.saturating_add(1).min(16);
        drop(rows);
        let token = Uuid::new_v4();
        let retry_after = now_ms.saturating_add(Self::operation_settlement_delay_ms(attempt));
        let changed = tx.execute(
            "UPDATE call_sfu_bindings SET provider_operation_token=?, provider_operation_key=?, provider_operation_identity=?, provider_retry_after_ms=?, provider_operation_attempt=? WHERE binding_id=? AND ended_at_ms IS NULL AND provider_retry_after_ms<=? AND (termination_requested_at_ms IS NOT NULL)=? AND (provider_operation_token IS NULL OR provider_operation_key=? OR ?=1)",
            crate::db_params![token.to_string(), key.as_db_value(), key.participant_identity(), retry_after, attempt, binding_id.to_string(), now_ms, i64::from(forced), key.as_db_value(), i64::from(forced)],
        )?;
        Ok((changed == 1).then_some(ProviderOperationClaim { token, attempt }))
    }

    fn operation_settlement_delay_ms(attempt: i64) -> i64 {
        PROVIDER_SETTLEMENT_MS
            .saturating_mul(1_i64 << attempt.saturating_sub(1).min(3))
            .min(600_000)
    }

    /// Check an exact operation reservation before accepting a durable
    /// removal decision in the same writer transaction.
    pub(crate) fn owns_provider_operation(
        tx: &mut WriteTransaction<'_, '_>,
        binding_id: BindingId,
        claim: ProviderOperationClaim,
    ) -> Result<bool, CallBindingError> {
        let mut rows = tx
            .query(
                "SELECT 1 FROM call_sfu_bindings WHERE binding_id=? AND ended_at_ms IS NULL AND provider_operation_token=?",
                crate::db_params![binding_id.to_string(), claim.token.to_string()],
            )?;
        Ok(rows.next_row().is_some())
    }

    /// Release only a definitively completed reservation. The write can be
    /// combined atomically with final binding termination. A known retryable
    /// result (e.g. occupied) can schedule backoff without an uncertain token.
    pub(crate) fn release_provider_operation(
        tx: &mut WriteTransaction<'_, '_>,
        binding_id: BindingId,
        claim: ProviderOperationClaim,
        retry_at_ms: Option<i64>,
    ) -> Result<bool, CallBindingError> {
        let attempt = if retry_at_ms.is_some() {
            claim.attempt
        } else {
            0
        };
        Ok(tx.execute(
            "UPDATE call_sfu_bindings SET provider_operation_token=NULL, provider_operation_key=NULL, provider_operation_identity=NULL, provider_retry_after_ms=?, provider_operation_attempt=? WHERE binding_id=? AND ended_at_ms IS NULL AND provider_operation_token=?",
            crate::db_params![retry_at_ms.unwrap_or(0), attempt, binding_id.to_string(), claim.token.to_string()],
        )? == 1)
    }

    /// Explicitly settle an abandoned ordinary intent after its quarantine.
    /// The caller must have independently established that the intent is
    /// no longer eligible to execute (superseded or abandoned by its
    /// producer). An expired timestamp alone never releases a reservation.
    pub(crate) fn settle_abandoned_operation(
        tx: &mut WriteTransaction<'_, '_>,
        binding_id: BindingId,
        intent_id: &CallTeardownIntentId,
        now_ms: i64,
    ) -> Result<bool, CallBindingError> {
        if now_ms < 0 {
            return Err(CallBindingError::InvalidTime);
        }
        let mut rows = tx.query(
            "SELECT provider_retry_after_ms FROM call_sfu_bindings WHERE binding_id=? AND ended_at_ms IS NULL AND provider_operation_key=?",
            crate::db_params![binding_id.to_string(), intent_id.as_str()],
        )?;
        let Some(row) = rows.next_row() else {
            return Ok(true);
        };
        let retry_after = row.get::<i64>(0)?;
        drop(rows);
        if retry_after > now_ms {
            return Ok(false);
        }
        Ok(tx.execute(
            "UPDATE call_sfu_bindings SET provider_operation_token=NULL, provider_operation_key=NULL, provider_operation_identity=NULL, provider_retry_after_ms=0, provider_operation_attempt=0 WHERE binding_id=? AND ended_at_ms IS NULL AND provider_operation_key=? AND provider_retry_after_ms<=?",
            crate::db_params![binding_id.to_string(), intent_id.as_str(), now_ms],
        )? == 1)
    }

    /// A known-safe retry (no RPC was issued, or its result was definitive)
    /// uses ordinary exponential backoff instead of the uncertainty window.
    pub(crate) fn provider_retry_at(claim: ProviderOperationClaim, now_ms: i64) -> i64 {
        let delay = (5_000_i64 << claim.attempt.saturating_sub(1).min(7)).min(600_000);
        now_ms.saturating_add(delay)
    }

    /// Record the first authenticated room-incarnation observation for an
    /// exact binding. The caller must already have validated binding evidence
    /// from the participant's authenticated token metadata. A different or
    /// stale SID cannot overwrite an existing proof.
    pub fn observe_room(
        tx: &mut WriteTransaction<'_, '_>,
        binding_id: BindingId,
        room_sid: &RoomSid,
    ) -> Result<bool, CallBindingError> {
        if tx.execute(
            "UPDATE call_sfu_bindings SET observed_room_sid=? WHERE binding_id=? AND ended_at_ms IS NULL AND termination_requested_at_ms IS NULL AND observed_room_sid IS NULL",
            crate::db_params![room_sid.as_str(), binding_id.to_string()],
        )? == 1 {
            return Ok(true);
        }
        Ok(Self::binding_in(tx, binding_id)?.is_some_and(|binding| {
            binding.end.is_none()
                && binding.termination_requested_at_ms.is_none()
                && binding.observed_room_sid.as_ref() == Some(room_sid)
        }))
    }

    /// A provider room_finished event can end only the observed SID of
    /// this exact current binding, and cannot release a forced drain.
    pub fn end_observed_room(
        tx: &mut WriteTransaction<'_, '_>,
        binding_id: BindingId,
        room_sid: &RoomSid,
        expected_admission_ms: i64,
        now_ms: i64,
    ) -> Result<bool, CallBindingError> {
        if now_ms < 0 {
            return Err(CallBindingError::InvalidTime);
        }
        let changed = tx.execute(
            "UPDATE call_sfu_bindings SET ended_at_ms=MAX(?, started_at_ms), end_reason='completed' WHERE binding_id=? AND ended_at_ms IS NULL AND termination_requested_at_ms IS NULL AND provider_operation_token IS NULL AND observed_room_sid=? AND last_admitted_at_ms=?",
            crate::db_params![now_ms, binding_id.to_string(), room_sid.as_str(), expected_admission_ms],
        )? == 1;
        if changed {
            crate::call_waiting_room::signal();
        }
        Ok(changed)
    }

    /// End exactly the addressed incarnation after ordinary provider
    /// completion. A late callback is a no-op. A pending forced drain is
    /// completed only by its worker after the provider operation confirms.
    pub fn end(
        tx: &mut WriteTransaction<'_, '_>,
        binding_id: BindingId,
        now_ms: i64,
        reason: BindingEndReason,
    ) -> Result<bool, CallBindingError> {
        if now_ms < 0 {
            return Err(CallBindingError::InvalidTime);
        }
        let changed = tx.execute(
            "UPDATE call_sfu_bindings SET ended_at_ms=MAX(?, started_at_ms), end_reason=? WHERE binding_id=? AND ended_at_ms IS NULL AND termination_requested_at_ms IS NULL AND provider_operation_token IS NULL",
            crate::db_params![now_ms, reason.as_str(), binding_id.to_string()],
        )? == 1;
        if changed {
            crate::call_waiting_room::signal();
        }
        Ok(changed)
    }

    /// The caller must have confirmed forced termination on the exact
    /// bound SFU and released its exact operation reservation in this transaction.
    pub fn end_drained(
        tx: &mut WriteTransaction<'_, '_>,
        binding_id: BindingId,
        now_ms: i64,
    ) -> Result<bool, CallBindingError> {
        if now_ms < 0 {
            return Err(CallBindingError::InvalidTime);
        }
        let changed = tx.execute(
            "UPDATE call_sfu_bindings SET ended_at_ms=MAX(?, started_at_ms, termination_requested_at_ms), end_reason=termination_cause, owner_end_recipients_json=NULL WHERE binding_id=? AND ended_at_ms IS NULL AND termination_requested_at_ms IS NOT NULL AND provider_operation_token IS NULL",
            crate::db_params![now_ms, binding_id.to_string()],
        )? == 1;
        if changed {
            crate::call_waiting_room::signal();
        }
        Ok(changed)
    }

    /// End an unobserved binding only after its initial JWT window expired,
    /// no admission refreshed the revision, and the exact provider confirmed
    /// absence before the admission-revision CAS in this transaction.
    pub fn end_unused(
        tx: &mut WriteTransaction<'_, '_>,
        binding_id: BindingId,
        expected_admission_ms: i64,
        cutoff_ms: i64,
        now_ms: i64,
    ) -> Result<bool, CallBindingError> {
        if now_ms < 0 || cutoff_ms > now_ms {
            return Err(CallBindingError::InvalidTime);
        }
        let changed = tx.execute(
            "UPDATE call_sfu_bindings SET ended_at_ms=MAX(?, started_at_ms), end_reason='cancelled' WHERE binding_id=? AND ended_at_ms IS NULL AND termination_requested_at_ms IS NULL AND provider_operation_token IS NULL AND observed_room_sid IS NULL AND last_admitted_at_ms=? AND last_admitted_at_ms<=?",
            crate::db_params![now_ms, binding_id.to_string(), expected_admission_ms, cutoff_ms],
        )? == 1;
        if changed {
            crate::call_waiting_room::signal();
        }
        Ok(changed)
    }

    /// End a binding no token was ever issued for. The statement matches
    /// [`CallBinding::only_started`], so nobody else can have been let in.
    pub(crate) fn end_unpublished(
        tx: &mut WriteTransaction<'_, '_>,
        binding_id: BindingId,
        now_ms: i64,
    ) -> Result<bool, CallBindingError> {
        if now_ms < 0 {
            return Err(CallBindingError::InvalidTime);
        }
        let changed = tx.execute(
            "UPDATE call_sfu_bindings SET ended_at_ms=MAX(?, started_at_ms), end_reason='cancelled' WHERE binding_id=? AND ended_at_ms IS NULL AND termination_requested_at_ms IS NULL AND provider_operation_token IS NULL AND observed_room_sid IS NULL AND last_admitted_at_ms=started_at_ms",
            crate::db_params![now_ms, binding_id.to_string()],
        )? == 1;
        if changed {
            crate::call_waiting_room::signal();
        }
        Ok(changed)
    }

    /// Retire a drained provider only after all its bindings have ended.
    /// The record remains available for delayed teardown references.
    pub fn retire_provider(
        tx: &mut WriteTransaction<'_, '_>,
        provider_id: ProviderId,
    ) -> Result<bool, CallBindingError> {
        Ok(tx.execute(
            "UPDATE call_sfu_providers SET state='retired', drain_deadline_ms=NULL WHERE provider_id=? AND state='draining' AND NOT EXISTS (SELECT 1 FROM call_sfu_bindings WHERE provider_id=? AND ended_at_ms IS NULL)",
            crate::db_params![provider_id.to_string(), provider_id.to_string()],
        )? == 1)
    }

    pub(crate) fn provider_draining_in(
        tx: &mut WriteTransaction<'_, '_>,
        id: ProviderId,
    ) -> Result<bool, CallBindingError> {
        let mut rows = tx.query(
            "SELECT 1 FROM call_sfu_providers WHERE provider_id=? AND state='draining'",
            crate::db_params![id.to_string()],
        )?;
        Ok(rows.next_row().is_some())
    }

    pub(crate) fn has_active_binding_in(
        tx: &mut WriteTransaction<'_, '_>,
        call_id: &CallId,
    ) -> Result<bool, CallBindingError> {
        let mut rows = tx.query(HAS_ACTIVE_BINDING_SQL, crate::db_params![call_id.as_str()])?;
        Ok(rows.next_row().is_some())
    }

    pub async fn active_binding(
        &self,
        call_id: &CallId,
    ) -> Result<Option<CallBinding>, CallBindingError> {
        let conn = self.db.guard().await?;
        first_binding(conn.query(
            &format!("SELECT {BINDING_COLUMNS} FROM call_sfu_bindings WHERE call_id=? AND ended_at_ms IS NULL"),
            crate::db_params![call_id.as_str()],
        ).await?)
    }

    /// A recorder may finish after the room has ended. Only a provider
    /// that actually carried this room can report a service event for it.
    pub(crate) async fn carried_call(
        &self,
        call: &CallId,
        endpoint: &WebsocketUrl,
        kind: ProviderKind,
    ) -> Result<bool, CallBindingError> {
        let conn = self.db.guard().await?;
        let mut rows = conn
            .query(
                "SELECT 1 FROM call_sfu_bindings b
             JOIN call_sfu_providers p ON p.provider_id=b.provider_id
             WHERE b.call_id=? AND p.ws_url=? AND p.kind=? LIMIT 1",
                crate::db_params![call.as_str(), endpoint.as_str(), kind.as_str()],
            )
            .await?;
        Ok(rows.next().await?.is_some())
    }

    pub async fn binding(&self, id: BindingId) -> Result<Option<CallBinding>, CallBindingError> {
        let conn = self.db.guard().await?;
        first_binding(
            conn.query(&binding_by_id_sql(), crate::db_params![id.to_string()])
                .await?,
        )
    }

    pub fn binding_in(
        tx: &mut WriteTransaction<'_, '_>,
        id: BindingId,
    ) -> Result<Option<CallBinding>, CallBindingError> {
        first_binding(tx.query(&binding_by_id_sql(), crate::db_params![id.to_string()])?)
    }

    /// [`Self::binding_in`] inside a read transaction.
    pub(crate) async fn binding_in_interactive(
        tx: &mut Transaction<'_>,
        id: BindingId,
    ) -> Result<Option<CallBinding>, CallBindingError> {
        first_binding(
            tx.query(&binding_by_id_sql(), crate::db_params![id.to_string()])
                .await?,
        )
    }

    pub async fn provider(
        &self,
        id: ProviderId,
    ) -> Result<Option<ProviderRecord>, CallBindingError> {
        let conn = self.db.guard().await?;
        first_provider(
            conn.query(
                &format!("SELECT {PROVIDER_COLUMNS} FROM call_sfu_providers WHERE provider_id=?"),
                crate::db_params![id.to_string()],
            )
            .await?,
        )
    }

    pub async fn providers(&self) -> Result<Vec<ProviderRecord>, CallBindingError> {
        let conn = self.db.guard().await?;
        let mut rows = conn.query(
            &format!("SELECT {PROVIDER_COLUMNS} FROM call_sfu_providers ORDER BY created_at_ms, provider_id"),
            (),
        ).await?;
        let mut records = Vec::new();
        while let Some(row) = rows.next().await? {
            records.push(decode_provider(&row)?);
        }
        Ok(records)
    }

    pub async fn active_bindings(&self) -> Result<Vec<CallBinding>, CallBindingError> {
        let conn = self.db.guard().await?;
        all_bindings(conn.query(
            &format!("SELECT {BINDING_COLUMNS} FROM call_sfu_bindings WHERE ended_at_ms IS NULL ORDER BY started_at_ms, binding_id"),
            (),
        ).await?)
    }

    pub async fn due_bindings(&self, now_ms: i64) -> Result<Vec<CallBinding>, CallBindingError> {
        let conn = self.db.guard().await?;
        all_bindings(conn.query(
            &format!("SELECT {BINDING_COLUMNS} FROM call_sfu_bindings WHERE ended_at_ms IS NULL AND provider_retry_after_ms<=? AND (termination_requested_at_ms IS NOT NULL OR provider_id IN (SELECT provider_id FROM call_sfu_providers WHERE state='draining' AND drain_deadline_ms<=?)) ORDER BY started_at_ms, binding_id"),
            crate::db_params![now_ms, now_ms],
        ).await?)
    }

    pub async fn absence_candidates_before(
        &self,
        cutoff_ms: i64,
    ) -> Result<Vec<CallBinding>, CallBindingError> {
        let conn = self.db.guard().await?;
        all_bindings(conn.query(
            &format!("SELECT {BINDING_COLUMNS} FROM call_sfu_bindings WHERE ended_at_ms IS NULL AND termination_requested_at_ms IS NULL AND observed_room_sid IS NULL AND last_admitted_at_ms<=? ORDER BY last_admitted_at_ms, binding_id"),
            crate::db_params![cutoff_ms],
        ).await?)
    }
}

fn active_binding_sql() -> String {
    format!(
        "SELECT {BINDING_COLUMNS} FROM call_sfu_bindings WHERE call_id=? AND ended_at_ms IS NULL"
    )
}

fn binding_by_id_sql() -> String {
    format!("SELECT {BINDING_COLUMNS} FROM call_sfu_bindings WHERE binding_id=?")
}

fn provider_by_id_sql() -> String {
    format!("SELECT {PROVIDER_COLUMNS} FROM call_sfu_providers WHERE provider_id=?")
}

const ROOM_WAITING_ROOM_SQL: &str =
    "SELECT NULL, (SELECT waiting_room_level FROM channels WHERE tenant_id=? AND id=?)";
const WAITING_ROOM_SQL: &str = "SELECT call.waiting_room_raise, room.waiting_room_level \
     FROM call_sfu_bindings AS call \
     LEFT JOIN channels AS room ON room.tenant_id=? AND room.id=? WHERE call.binding_id=?";

/// The parameters of [`WAITING_ROOM_SQL`], `None` for a 1:1 call.
fn waiting_room_params(
    binding: &CallBinding,
    tenant: &DomainPart,
) -> Option<Vec<crate::db::Value>> {
    let CallRoomOwner::MucRoom(room) = CallRoomOwner::parse(binding.call_id.as_str())? else {
        return None;
    };
    Some(crate::db_params![
        tenant.as_str(),
        // A room whose address names no channel matches no row.
        waddle_xmpp::parse_managed_room_jid(&room),
        binding.id.to_string(),
    ])
}

fn decode_waiting_room(mut rows: Rows) -> Result<CallWaitingRoom, CallBindingError> {
    let row = rows.next_row().ok_or(CallBindingError::InvalidRecord)?;
    let level = |column| -> Result<Option<WaitingRoomLevel>, CallBindingError> {
        row.get::<Option<String>>(column)?
            .map(|stored| stored.parse())
            .transpose()
            .map_err(|_| CallBindingError::InvalidRecord)
    };
    let raise = level(0)?;
    let Some(room) = level(1)? else {
        return Ok(CallWaitingRoom::RoomNotOnRecord);
    };
    Ok(CallWaitingRoom::Level(
        raise.map_or(room, |raise| raise.max(room)),
    ))
}

const LOCKED_SQL: &str =
    "SELECT 1 FROM call_admission WHERE binding_id=? AND account='' AND decision='locked'";
const HAS_ACTIVE_BINDING_SQL: &str =
    "SELECT 1 FROM call_sfu_bindings WHERE call_id=? AND ended_at_ms IS NULL";
const OPERATION_IDENTITY_SQL: &str = "SELECT provider_operation_identity FROM call_sfu_bindings WHERE binding_id=? AND provider_operation_token IS NOT NULL";
const ADMISSION_UPDATE_SQL: &str = "UPDATE call_sfu_bindings SET last_admitted_at_ms=? WHERE binding_id=? AND ended_at_ms IS NULL AND termination_requested_at_ms IS NULL AND last_admitted_at_ms=?";

/// The BEGIN IMMEDIATE writer remains held through the admission marker CAS.
/// An empty scope is a conservative all-identity fence.
fn operation_blocks_admission(
    mut rows: Rows,
    identities: &[Identity],
) -> Result<bool, CallBindingError> {
    let Some(row) = rows.next_row() else {
        return Ok(false);
    };
    let target: Option<String> = row.get(0)?;
    let target = target
        .as_deref()
        .and_then(|target| target.parse::<jid::FullJid>().ok());
    Ok(identities.is_empty()
        || target.is_none_or(|target| {
            identities
                .iter()
                .any(|identity| identity.as_jid() == &target)
        }))
}

/// Decide an admission from the rows read in its transaction: the binding
/// with its refreshed marker, and the marker the CAS must still find.
fn admission_decision(
    mut existing: CallBinding,
    blocked: bool,
    provider: Option<ProviderRecord>,
    now_ms: i64,
) -> Result<(CallBinding, i64), CallBindingError> {
    if existing.termination_requested_at_ms.is_some() || blocked {
        return Err(CallBindingError::TerminationInProgress);
    }
    let provider = provider.ok_or(CallBindingError::InvalidRecord)?;
    match provider.state {
        ProviderState::Draining { deadline_ms } if deadline_ms <= now_ms => {
            return Err(CallBindingError::DrainDeadlineReached);
        }
        ProviderState::Retired => return Err(CallBindingError::InvalidRecord),
        _ => {}
    }
    let previous = existing.last_admitted_at_ms;
    existing.last_admitted_at_ms = now_ms.max(
        previous
            .checked_add(1)
            .ok_or(CallBindingError::InvalidTime)?,
    );
    Ok((existing, previous))
}

fn admission_params(admitted: &CallBinding, previous: i64) -> Vec<crate::db::Value> {
    crate::db_params![
        admitted.last_admitted_at_ms,
        admitted.id.to_string(),
        previous
    ]
}

fn first_provider(mut rows: Rows) -> Result<Option<ProviderRecord>, CallBindingError> {
    rows.next_row().as_ref().map(decode_provider).transpose()
}

fn first_binding(mut rows: Rows) -> Result<Option<CallBinding>, CallBindingError> {
    rows.next_row().as_ref().map(decode_binding).transpose()
}

fn all_bindings(mut rows: Rows) -> Result<Vec<CallBinding>, CallBindingError> {
    let mut bindings = Vec::new();
    while let Some(row) = rows.next_row() {
        bindings.push(decode_binding(&row)?);
    }
    Ok(bindings)
}

fn decode_uuid(raw: &str) -> Result<Uuid, CallBindingError> {
    Uuid::parse_str(raw).map_err(|_| CallBindingError::InvalidRecord)
}

fn decode_optional_integer<T: TryFrom<i64>>(
    row: &Row,
    index: usize,
) -> Result<Option<T>, CallBindingError> {
    row.get::<Option<i64>>(index)?
        .map(|value| T::try_from(value).map_err(|_| CallBindingError::InvalidRecord))
        .transpose()
}

fn decode_provider(row: &Row) -> Result<ProviderRecord, CallBindingError> {
    let id = ProviderId(decode_uuid(&row.get::<String>(0)?)?);
    let kind = ProviderKind::parse(&row.get::<String>(1)?)?;
    let endpoint: String = row.get(2)?;
    let api_key: String = row.get(3)?;
    let descriptor = match kind {
        ProviderKind::Shared => ProviderDescriptor::shared(
            validated_endpoint(&endpoint, ProviderKind::Shared)?,
            &ApiKey::new(api_key),
        )?,
        ProviderKind::Dedicated => ProviderDescriptor::dedicated(&TenantSfuSpec {
            ws_url: endpoint,
            api_key,
            api_secret_file: row.get(4)?,
            webhook_secret_file: row.get(5)?,
            webhook_api_key: row.get(15)?,
            turn_host: row.get(6)?,
            turn_tls_port: decode_optional_integer(row, 7)?,
            turn_udp_port: decode_optional_integer(row, 8)?,
            turn_shared_secret_file: row.get(9)?,
            token_ttl_seconds: decode_optional_integer(row, 13)?,
            turn_ttl_seconds: decode_optional_integer(row, 14)?,
        })?,
    };
    let state: String = row.get(10)?;
    let created_at_ms: i64 = row.get(11)?;
    let deadline: Option<i64> = row.get(12)?;
    let state = match (state.as_str(), deadline) {
        ("accepting", None) => ProviderState::Accepting,
        ("draining", Some(deadline_ms)) if deadline_ms >= created_at_ms => {
            ProviderState::Draining { deadline_ms }
        }
        ("retired", None) => ProviderState::Retired,
        _ => return Err(CallBindingError::InvalidRecord),
    };
    Ok(ProviderRecord {
        id,
        descriptor,
        state,
        created_at_ms,
    })
}

fn decode_binding(row: &Row) -> Result<CallBinding, CallBindingError> {
    let id = BindingId::from_uuid(decode_uuid(&row.get::<String>(0)?)?);
    let call_id =
        CallId::try_new(row.get::<String>(1)?).map_err(|_| CallBindingError::InvalidRecord)?;
    let provider_id = ProviderId(decode_uuid(&row.get::<String>(2)?)?);
    let started_at_ms: i64 = row.get(3)?;
    let ended_at_ms: Option<i64> = row.get(4)?;
    let reason: Option<String> = row.get(5)?;
    let end = match (ended_at_ms, reason) {
        (None, None) => None,
        (Some(ended_at_ms), Some(reason)) if ended_at_ms >= started_at_ms => Some(BindingEnd {
            ended_at_ms,
            reason: BindingEndReason::parse(&reason)?,
        }),
        _ => return Err(CallBindingError::InvalidRecord),
    };
    let termination_requested_at_ms: Option<i64> = row.get(6)?;
    if termination_requested_at_ms.is_some_and(|requested| {
        requested < started_at_ms
            || end.is_some_and(|end| {
                end.ended_at_ms < requested
                    || !matches!(
                        end.reason,
                        BindingEndReason::SfuDrained
                            | BindingEndReason::TenantOwner
                            | BindingEndReason::DeploymentOperator
                    )
            })
    }) {
        return Err(CallBindingError::InvalidRecord);
    }
    let observed_room_sid = row
        .get::<Option<String>>(7)?
        .map(RoomSid::try_new)
        .transpose()
        .map_err(|_| CallBindingError::InvalidRecord)?;
    let last_admitted_at_ms: i64 = row.get(8)?;
    if last_admitted_at_ms < started_at_ms {
        return Err(CallBindingError::InvalidRecord);
    }
    Ok(CallBinding {
        id,
        call_id,
        provider_id,
        started_at_ms,
        end,
        termination_requested_at_ms,
        observed_room_sid,
        last_admitted_at_ms,
    })
}
