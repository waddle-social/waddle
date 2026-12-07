use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;
use jid::BareJid;
use kameo::actor::ActorRef;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, OnceCell, RwLock};
use tracing::info;
use uuid::Uuid;
use waddle_broker::admission::invocation::{
    InvocationPrincipal, PayerSelection, SignedInferenceInvocation,
};
use waddle_broker::admission::replica_fence::{BrokerReplicaFence, BROKER_FENCE_TICK};
use waddle_broker::admission::service::{
    AdmitInvocationInput, BrokerAdmissionService, TraceRecorder,
};
use waddle_broker::admission::turso::TursoAdmissionLedgerStore;
use waddle_broker::admission::ReplicaFenceStore;
use waddle_broker::authz::local::LocalPermissionBackend;
use waddle_broker::authz::AuthzCallerRole;
use waddle_broker::custody::BrokerCustodyService;
use waddle_broker::egress::client::{
    BrokerEgressClient, EgressError, EgressInferenceRequest, ExpectedEgressBinding,
    ProviderOperationWire,
};
use waddle_broker::egress::profile::EgressProfileRegistry;
use waddle_broker::idp_proof::{AuthProvenance, DeviceKeyRegistry};
use waddle_broker::key_hierarchy::KeyHierarchyService;
use waddle_broker::kms::local::LocalKmsProvider;
use waddle_broker::kms::scaleway::ScalewayKmsProvider;
use waddle_broker::kms::vault::VaultTransitKmsProvider;
use waddle_broker::kms::KmsProvider;
use waddle_broker::ledger::turso::TursoLedgerStore;
use waddle_broker::ledger::{DestructionLedgerStore, DestructionTargetKind, StoredEnvelopeRecord};
use waddle_broker_core::admission::{
    AdmissionLedgerStore, AttemptId, AttemptOutcome, BudgetLimits, RoomScopeKey, RunId, StepId,
};
use waddle_broker_core::boot_clock::SystemBootClock;
use waddle_broker_core::holder_pop::{
    verify_channel_bound_holder, HolderKeypair, TLS_EXPORTER_CHANNEL_BINDING_LEN,
};
use waddle_broker_core::identity::{AccountId, HolderInstance, SpiffeId, TenantId};
use waddle_broker_core::permission::PermissionBackend;
use waddle_extensions::host_tools::{InvocationContext, InvocationKind};
use waddle_extensions::runtime::{
    ExtensionInferenceHost, HostInferenceChunk, HostInferenceError, HostInferenceErrorCode,
    HostInferenceMessage, HostInferenceRequest, InferenceCredentialRef, OpenedInferenceStream,
    StreamCancelHandle, StreamItem, VerifiedInferenceUsage, DEFAULT_MAX_STREAM_CHUNK_BYTES,
    DEFAULT_STREAM_CHANNEL_CAPACITY,
};

use crate::config::{BrokerKmsProviderConfig, BrokerRuntimeConfig};
use crate::db::actor::{DbActor, DbQueryOne};
use crate::db::{row_value, ValueExt};
use crate::server::routes::websocket::WebSocketState;
use crate::server::tenant_inference_policy::{
    InProcessTenantSpendGate, RoutingTenantInferencePolicySource, SpendSettlement,
    TenantInferencePolicy, TenantInferencePolicySource, TenantSpendGate,
};

#[derive(Default)]
pub(crate) struct DeferredExtensionInferenceHost {
    inner: OnceCell<Arc<dyn ExtensionInferenceHost>>,
}

impl DeferredExtensionInferenceHost {
    pub(crate) fn set(&self, host: Arc<dyn ExtensionInferenceHost>) {
        let _ = self.inner.set(host);
    }

    fn host(&self) -> Result<&Arc<dyn ExtensionInferenceHost>, HostInferenceError> {
        self.inner.get().ok_or_else(|| {
            HostInferenceError::new(
                HostInferenceErrorCode::Denied,
                "brokered inference host is not wired into the server",
            )
        })
    }
}

#[async_trait]
impl ExtensionInferenceHost for DeferredExtensionInferenceHost {
    async fn start_stream(
        &self,
        context: &InvocationContext,
        request: HostInferenceRequest,
    ) -> Result<OpenedInferenceStream, HostInferenceError> {
        self.host()?.start_stream(context, request).await
    }
}

/// Resolves canonical requester accounts, enrolled broker credential IDs, and
/// signed member invocations for a given `(tenant_id, context, request)`
/// without exposing raw secrets to cells or guests.
#[async_trait]
pub trait BrokerCredentialResolver: Send + Sync {
    async fn resolve_requester_account(
        &self,
        tenant_id: &TenantId,
        requester: &BareJid,
    ) -> Result<(AccountId, AuthProvenance), HostInferenceError>;

    async fn resolve_tenant_credential(
        &self,
        tenant_id: &TenantId,
        provider: &str,
        credential_name: &str,
    ) -> Result<Uuid, HostInferenceError>;

    async fn resolve_member_invocation(
        &self,
        tenant_id: &TenantId,
        context: &InvocationContext,
        provider: &str,
    ) -> Result<(AccountId, Uuid, SignedInferenceInvocation), HostInferenceError>;
}

/// Event emitted to a room strictly after broker admission succeeds and
/// strictly before inference egress begins.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoomDisclosureEvent {
    pub tenant_id: TenantId,
    pub room_jid: BareJid,
    pub requester: Option<BareJid>,
    pub plugin_id: String,
    pub provider: String,
    pub model: String,
    pub attempt_id: AttemptId,
}

/// Server-owned sink for post-admission, pre-egress room disclosure of room
/// `/ai` or interactive launch invocations.
#[async_trait]
pub trait RoomDisclosureEmitter: Send + Sync {
    async fn emit_room_disclosure(
        &self,
        event: &RoomDisclosureEvent,
    ) -> Result<(), HostInferenceError>;
}

/// No-op disclosure emitter used when unit tests or headless callers supply
/// their own isolation harness.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopRoomDisclosureEmitter;

#[async_trait]
impl RoomDisclosureEmitter for NoopRoomDisclosureEmitter {
    async fn emit_room_disclosure(
        &self,
        _event: &RoomDisclosureEvent,
    ) -> Result<(), HostInferenceError> {
        Ok(())
    }
}

/// Production room disclosure emitter broadcasting a room system message via
/// the XMPP interpreter pipeline after admission and before egress.
pub struct ServerRoomDisclosureEmitter {
    state: Arc<WebSocketState>,
}

impl ServerRoomDisclosureEmitter {
    /// Construct a room disclosure emitter backed by `state`.
    pub fn new(state: Arc<WebSocketState>) -> Self {
        Self { state }
    }
}

#[async_trait]
impl RoomDisclosureEmitter for ServerRoomDisclosureEmitter {
    async fn emit_room_disclosure(
        &self,
        event: &RoomDisclosureEvent,
    ) -> Result<(), HostInferenceError> {
        let requester_label = event
            .requester
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_else(|| "a room member".to_owned());
        let disclosure_body = format!(
            "{requester_label} invoked /{} in this room (provider={}, model={})",
            event.plugin_id, event.provider, event.model
        );
        let mut msg =
            xmpp_parsers::message::Message::new(Some(jid::Jid::from(event.room_jid.clone())));
        msg.from = Some(jid::Jid::from(event.room_jid.clone()));
        msg.type_ = xmpp_parsers::message::MessageType::Groupchat;
        msg.bodies
            .insert(xmpp_parsers::message::Lang(String::new()), disclosure_body);
        let deps = crate::server::routes::websocket::interpret_loop::build_interpret_deps(
            &self.state,
            None,
        );
        if crate::server::routes::interpret::broadcast_room_system_message(
            &deps,
            event.room_jid.clone(),
            Box::new(msg),
        )
        .await
        .is_none()
        {
            return Err(HostInferenceError::new(
                HostInferenceErrorCode::TemporaryFailure,
                "failed to broadcast room disclosure before inference egress",
            ));
        }
        Ok(())
    }
}

/// Configuration for [`BrokerExtensionInferenceHost`].
#[derive(Debug, Clone)]
pub struct BrokerExtensionInferenceHostConfig {
    pub trust_domain: String,
    pub holder: HolderInstance,
    pub peer_spiffe_id: SpiffeId,
    pub channel_binding: [u8; TLS_EXPORTER_CHANNEL_BINDING_LEN],
    pub default_budget: BudgetLimits,
    pub default_deployment: String,
    pub default_reserved_spend_microcents: u64,
}

/// Production [`ExtensionInferenceHost`] bridging `waddle-extensions` Wasm
/// components to [`BrokerAdmissionService`] and [`BrokerEgressClient`].
pub struct BrokerExtensionInferenceHost<L> {
    trust_domain: String,
    admission: Arc<BrokerAdmissionService<L>>,
    egress: Arc<BrokerEgressClient>,
    holder: HolderInstance,
    peer_spiffe_id: SpiffeId,
    channel_binding: [u8; TLS_EXPORTER_CHANNEL_BINDING_LEN],
    credential_resolver: Arc<dyn BrokerCredentialResolver>,
    disclosure_emitter: Arc<dyn RoomDisclosureEmitter>,
    tenants: Arc<dyn TenantInferencePolicySource>,
    spend_gate: Arc<dyn TenantSpendGate>,
    default_budget: BudgetLimits,
    default_deployment: String,
    default_reserved_spend_microcents: u64,
}

impl<L> BrokerExtensionInferenceHost<L>
where
    L: AdmissionLedgerStore + Send + Sync + 'static,
{
    /// Construct a brokered inference host backed by `admission` and `egress`.
    /// `tenants` is the only source of which tenant may use which provider
    /// and model; a tenant it has no policy for is denied.
    pub fn new(
        config: BrokerExtensionInferenceHostConfig,
        admission: Arc<BrokerAdmissionService<L>>,
        egress: Arc<BrokerEgressClient>,
        credential_resolver: Arc<dyn BrokerCredentialResolver>,
        tenants: Arc<dyn TenantInferencePolicySource>,
    ) -> Self {
        Self {
            trust_domain: config.trust_domain,
            admission,
            egress,
            holder: config.holder,
            peer_spiffe_id: config.peer_spiffe_id,
            channel_binding: config.channel_binding,
            credential_resolver,
            disclosure_emitter: Arc::new(NoopRoomDisclosureEmitter),
            tenants,
            spend_gate: Arc::new(InProcessTenantSpendGate::new()),
            default_budget: config.default_budget,
            default_deployment: config.default_deployment,
            default_reserved_spend_microcents: config.default_reserved_spend_microcents,
        }
    }

    /// Configure the post-admission, pre-egress room disclosure emitter.
    pub fn with_disclosure_emitter(
        mut self,
        disclosure_emitter: Arc<dyn RoomDisclosureEmitter>,
    ) -> Self {
        self.disclosure_emitter = disclosure_emitter;
        self
    }

    /// Replace the per-tenant spend gate.
    pub fn with_spend_gate(mut self, spend_gate: Arc<dyn TenantSpendGate>) -> Self {
        self.spend_gate = spend_gate;
        self
    }
}

impl<L> BrokerExtensionInferenceHost<L>
where
    L: AdmissionLedgerStore + Send + Sync + 'static,
{
    /// Admit the invoking tenant before any credential is resolved and
    /// before any admission row or reservation exists: the tenant must be
    /// active, an interactive requester must belong to it, and its policy
    /// must approve the requested provider and model.
    fn authorize_tenant(
        &self,
        tenant_id: &TenantId,
        context: &InvocationContext,
        request: &HostInferenceRequest,
    ) -> Result<Arc<TenantInferencePolicy>, HostInferenceError> {
        let Some(account_domain) = self.tenants.account_domain(tenant_id) else {
            return Err(HostInferenceError::new(
                HostInferenceErrorCode::Denied,
                "invoking tenant is not active",
            ));
        };
        if matches!(
            context.kind,
            InvocationKind::Command | InvocationKind::Launch
        ) {
            if let Some(requester) = context.requester.as_ref() {
                if requester.domain().as_str() != account_domain.as_str() {
                    return Err(HostInferenceError::new(
                        HostInferenceErrorCode::Denied,
                        "requester does not belong to the invoking tenant",
                    ));
                }
            }
        }
        let Some(policy) = self.tenants.policy(tenant_id) else {
            return Err(HostInferenceError::new(
                HostInferenceErrorCode::Denied,
                "invoking tenant has no inference policy",
            ));
        };
        if !policy.approves_provider(&request.provider) {
            return Err(HostInferenceError::new(
                HostInferenceErrorCode::Denied,
                "provider is not approved for the invoking tenant",
            ));
        }
        if !policy.approves_model(&request.model) {
            return Err(HostInferenceError::new(
                HostInferenceErrorCode::Denied,
                "model is not approved for the invoking tenant",
            ));
        }
        Ok(policy)
    }
}

#[async_trait]
impl<L> ExtensionInferenceHost for BrokerExtensionInferenceHost<L>
where
    L: AdmissionLedgerStore + Send + Sync + 'static,
{
    async fn start_stream(
        &self,
        context: &InvocationContext,
        request: HostInferenceRequest,
    ) -> Result<OpenedInferenceStream, HostInferenceError> {
        let verified_holder =
            verify_channel_bound_holder(&self.peer_spiffe_id, &self.channel_binding, &self.holder)
                .map_err(|_| {
                    HostInferenceError::new(
                        HostInferenceErrorCode::Denied,
                        "cell holder SPIFFE/tls-exporter authentication failed",
                    )
                })?;

        let tenant_id = context.tenant_id.clone().ok_or_else(|| {
            HostInferenceError::new(
                HostInferenceErrorCode::Denied,
                "canonical tenant_id is required for brokered inference",
            )
        })?;

        let policy = self.authorize_tenant(&tenant_id, context, &request)?;
        let deployment = if request.deployment.trim().is_empty() {
            self.default_deployment.clone()
        } else {
            request.deployment.clone()
        };
        if policy.zdr_required()
            && self.egress.profile_zero_data_retention(
                &request.provider,
                &deployment,
                &request.model,
                ProviderOperationWire::ChatCompletions,
            ) != Some(true)
        {
            return Err(HostInferenceError::new(
                HostInferenceErrorCode::Denied,
                "tenant requires zero data retention",
            ));
        }

        let room_scope = RoomScopeKey {
            scope_id: context
                .source_room
                .as_ref()
                .map(|r| r.as_str().to_owned())
                .unwrap_or_else(|| format!("waddle:{}", context.waddle_id.as_str())),
        };
        let extension_digest = sha256_digest(context.plugin_id.as_str().as_bytes());
        let command_digest = sha256_digest(
            format!(
                "{}:{}:{}:{}",
                context.plugin_id.as_str(),
                request.provider,
                request.deployment,
                request.model
            )
            .as_bytes(),
        );
        let now_ms = Utc::now().timestamp_millis();

        let (principal, payer, signed_invocation, invocation_nonce, expires_at_ms, budget) =
            match &request.credential {
                InferenceCredentialRef::Tenant(name) => {
                    let cred_id = self
                        .credential_resolver
                        .resolve_tenant_credential(&tenant_id, &request.provider, name)
                        .await?;
                    let principal = match context.kind {
                        InvocationKind::RoomMessageObserve => InvocationPrincipal::Observation,
                        InvocationKind::ProviderWebhook => InvocationPrincipal::Webhook,
                        InvocationKind::MessageHook => InvocationPrincipal::Schedule,
                        InvocationKind::Command | InvocationKind::Launch => {
                            let Some(requester) = context.requester.as_ref() else {
                                return Err(HostInferenceError::new(
                                    HostInferenceErrorCode::Denied,
                                    "interactive command or launch requires an authenticated requester",
                                ));
                            };
                            let (account_id, provenance) = self
                                .credential_resolver
                                .resolve_requester_account(&tenant_id, requester)
                                .await?;
                            InvocationPrincipal::LocalMember {
                                account_id,
                                provenance,
                            }
                        }
                        _ => {
                            return Err(HostInferenceError::new(
                                HostInferenceErrorCode::Denied,
                                "unsupported invocation kind for brokered inference",
                            ));
                        }
                    };
                    (
                        principal,
                        PayerSelection::Tenant {
                            credential_id: cred_id,
                        },
                        None,
                        random_nonce32(),
                        now_ms + 60_000,
                        self.default_budget,
                    )
                }
                InferenceCredentialRef::InvokingUser(provider_name) => {
                    if !matches!(
                        context.kind,
                        InvocationKind::Command | InvocationKind::Launch
                    ) || context.requester.is_none()
                    {
                        return Err(HostInferenceError::new(
                            HostInferenceErrorCode::Denied,
                            "invoking-user credential requires an interactive user invocation",
                        ));
                    }
                    let (account_id, cred_id, signed) = self
                        .credential_resolver
                        .resolve_member_invocation(&tenant_id, context, provider_name)
                        .await?;
                    let nonce = signed.nonce;
                    let exp = signed.expires_at_ms;
                    let signed_budget = signed.budget;
                    (
                        InvocationPrincipal::LocalMember {
                            account_id,
                            provenance: AuthProvenance::ExternalIdp,
                        },
                        PayerSelection::Member {
                            account_id,
                            credential_id: cred_id,
                        },
                        Some(signed),
                        nonce,
                        exp,
                        signed_budget,
                    )
                }
            };

        let mut budget = budget;
        let (mut settlement, headroom) = SpendSettlement::reserve(
            Arc::clone(&self.spend_gate),
            tenant_id.clone(),
            policy.max_spend_microcents(),
            self.default_reserved_spend_microcents
                .min(budget.max_spend_microcents),
        )?;
        if signed_invocation.is_none() {
            budget.max_spend_microcents = budget.max_spend_microcents.min(headroom);
        }
        let reserved_spend = self
            .default_reserved_spend_microcents
            .min(budget.max_spend_microcents);
        let estimated_input_tokens = estimate_input_tokens(&request.messages);

        let admit_input = AdmitInvocationInput {
            attempt_id: AttemptId::new_v4(),
            run_id: RunId::new_v4(),
            step_id: StepId::new(0),
            trust_domain: self.trust_domain.clone(),
            tenant_id: tenant_id.clone(),
            principal,
            extension_id: context.plugin_id.as_str().to_owned(),
            extension_digest_sha256: extension_digest,
            provider: request.provider.clone(),
            payer,
            room_or_space: room_scope.clone(),
            holder: verified_holder.into_inner(),
            command_digest_sha256: command_digest,
            invocation_nonce,
            expires_at_ms,
            reserved_spend_microcents: reserved_spend,
            budget,
            signed_invocation,
            now_ms,
        };

        let admitted = self
            .admission
            .admit_invocation(admit_input)
            .await
            .map_err(|_| {
                settlement.refund();
                HostInferenceError::new(
                    HostInferenceErrorCode::Denied,
                    "broker admission denied inference invocation",
                )
            })?;

        if matches!(
            context.kind,
            InvocationKind::Command | InvocationKind::Launch
        ) {
            if let Some(room_jid) = context.source_room.clone() {
                let disclosure = RoomDisclosureEvent {
                    tenant_id: tenant_id.clone(),
                    room_jid,
                    requester: context.requester.clone(),
                    plugin_id: context.plugin_id.as_str().to_owned(),
                    provider: request.provider.clone(),
                    model: request.model.clone(),
                    attempt_id: admitted.receipt.attempt_id,
                };
                if let Err(err) = self
                    .disclosure_emitter
                    .emit_room_disclosure(&disclosure)
                    .await
                {
                    let _ = self
                        .admission
                        .reconcile_attempt(
                            admitted.receipt.attempt_id,
                            AttemptOutcome::FailedBeforeSend,
                        )
                        .await;
                    settlement.refund();
                    return Err(err);
                }
            }
        }

        let mut body_map = Map::new();
        body_map.insert("model".to_owned(), Value::String(request.model.clone()));
        body_map.insert("stream".to_owned(), Value::Bool(true));
        let messages: Vec<Value> = request
            .messages
            .iter()
            .map(|m| json!({"role": m.role, "content": m.content}))
            .collect();
        body_map.insert("messages".to_owned(), Value::Array(messages));
        if let Some(max_out) = request.max_output_tokens {
            let capped = u64::from(max_out).min(admitted.dispatch_context.budget.max_output_tokens);
            if capped == 0 {
                let _ = self
                    .admission
                    .reconcile_attempt(
                        admitted.receipt.attempt_id,
                        AttemptOutcome::FailedBeforeSend,
                    )
                    .await;
                settlement.refund();
                return Err(HostInferenceError::new(
                    HostInferenceErrorCode::InvalidRequest,
                    "max_output_tokens must be greater than zero",
                ));
            }
            body_map.insert("max_output_tokens".to_owned(), Value::Number(capped.into()));
        }

        let egress_req = EgressInferenceRequest {
            provider: request.provider.clone(),
            deployment: deployment.clone(),
            model: request.model.clone(),
            operation: ProviderOperationWire::ChatCompletions,
            requested_path: None,
            body_json: Value::Object(body_map),
            stream: true,
        };

        let expected = ExpectedEgressBinding {
            trust_domain: &self.trust_domain,
            extension_id: context.plugin_id.as_str(),
            extension_digest_sha256: extension_digest,
            room_or_space: &room_scope.scope_id,
            command_digest_sha256: command_digest,
            deployment: &deployment,
            model: &request.model,
            operation: ProviderOperationWire::ChatCompletions,
            require_zdr: policy.zdr_required(),
        };

        let mut egress_stream = match self
            .egress
            .execute_streaming_checked(&admitted, &egress_req, expected)
            .await
        {
            Ok(stream) => stream,
            Err(err) => {
                let outcome = pre_stream_error_outcome(&err, reserved_spend);
                if matches!(outcome, AttemptOutcome::FailedBeforeSend) {
                    settlement.refund();
                }
                let _ = self
                    .admission
                    .reconcile_attempt(admitted.receipt.attempt_id, outcome)
                    .await;
                return Err(map_egress_err(err));
            }
        };

        let (cancel, mut host_cancel_rx) = StreamCancelHandle::new();
        let (item_tx, item_rx) = mpsc::channel(DEFAULT_STREAM_CHANNEL_CAPACITY);
        let mut admit_cancel_rx = admitted.cancel_rx.clone();
        let admission = Arc::clone(&self.admission);
        let attempt_id = admitted.receipt.attempt_id;
        let admitted_budget = admitted.dispatch_context.budget;
        let provider_id = request.provider;
        let model_id = request.model;

        tokio::spawn(async move {
            // Settles the tenant's reserved spend on every exit of the pump.
            let _settlement = settlement;
            let mut seq = 0u64;
            let mut total_output_bytes = 0u64;
            let mut sse_buf = Vec::new();
            let mut parsed_usage = StreamUsageAccumulator::default();
            loop {
                if *admit_cancel_rx.borrow() {
                    egress_stream.cancel_sync();
                    let _ = admission
                        .reconcile_attempt(
                            attempt_id,
                            AttemptOutcome::Canceled {
                                actual_spend_microcents: reserved_spend,
                            },
                        )
                        .await;
                    let _ = item_tx.try_send(StreamItem::Error(HostInferenceError::new(
                        HostInferenceErrorCode::Canceled,
                        "inference stream canceled by broker replica fence",
                    )));
                    break;
                }
                if *host_cancel_rx.borrow() {
                    egress_stream.cancel_sync();
                    let _ = admission
                        .reconcile_attempt(
                            attempt_id,
                            AttemptOutcome::Canceled {
                                actual_spend_microcents: reserved_spend,
                            },
                        )
                        .await;
                    break;
                }
                tokio::select! {
                    biased;
                    changed = admit_cancel_rx.changed() => {
                        if changed.is_err() || *admit_cancel_rx.borrow() {
                            egress_stream.cancel_sync();
                            let _ = admission
                                .reconcile_attempt(
                                    attempt_id,
                                    AttemptOutcome::Canceled {
                                        actual_spend_microcents: reserved_spend,
                                    },
                                )
                                .await;
                            let _ = item_tx.try_send(StreamItem::Error(HostInferenceError::new(
                                HostInferenceErrorCode::Canceled,
                                "inference stream canceled by broker replica fence",
                            )));
                            break;
                        }
                    }
                    changed = host_cancel_rx.changed() => {
                        if changed.is_err() || *host_cancel_rx.borrow() {
                            egress_stream.cancel_sync();
                            let _ = admission
                                .reconcile_attempt(
                                    attempt_id,
                                    AttemptOutcome::Canceled {
                                        actual_spend_microcents: reserved_spend,
                                    },
                                )
                                .await;
                            break;
                        }
                    }
                    chunk_res = egress_stream.next_chunk() => {
                        match chunk_res {
                            Ok(Some(chunk)) => {
                                total_output_bytes = total_output_bytes.saturating_add(chunk.data.len() as u64);
                                parsed_usage.ingest(&mut sse_buf, &chunk.data);
                                let item = StreamItem::Chunk(HostInferenceChunk {
                                    delta: chunk.data,
                                    sequence: seq,
                                    finish_reason: None,
                                });
                                seq = seq.saturating_add(1);
                                let send_ok = tokio::select! {
                                    biased;
                                    _ = host_cancel_rx.changed() => false,
                                    _ = admit_cancel_rx.changed() => {
                                        let _ = item_tx.try_send(StreamItem::Error(HostInferenceError::new(
                                            HostInferenceErrorCode::Canceled,
                                            "inference stream canceled by broker replica fence",
                                        )));
                                        false
                                    }
                                    res = item_tx.send(item) => res.is_ok(),
                                };
                                if !send_ok {
                                    egress_stream.cancel_sync();
                                    let _ = admission
                                        .reconcile_attempt(
                                            attempt_id,
                                            AttemptOutcome::Canceled {
                                                actual_spend_microcents: reserved_spend,
                                            },
                                        )
                                        .await;
                                    break;
                                }
                            }
                            Ok(None) => {
                                parsed_usage.finish(&mut sse_buf);
                                let final_input_tokens = parsed_usage
                                    .input_tokens
                                    .unwrap_or(estimated_input_tokens)
                                    .min(admitted_budget.max_input_tokens);
                                let final_output_tokens = parsed_usage
                                    .output_tokens
                                    .unwrap_or_else(|| {
                                        if total_output_bytes == 0 {
                                            0
                                        } else {
                                            total_output_bytes.div_ceil(4)
                                        }
                                    })
                                    .min(admitted_budget.max_output_tokens);
                                let _ = admission
                                    .reconcile_attempt(
                                        attempt_id,
                                        AttemptOutcome::Completed {
                                            input_tokens: final_input_tokens,
                                            output_tokens: final_output_tokens,
                                            actual_spend_microcents: reserved_spend,
                                        },
                                    )
                                    .await;
                                let _ = item_tx
                                    .send(StreamItem::EndOfStream(VerifiedInferenceUsage {
                                        provider: provider_id,
                                        model: model_id,
                                        input_tokens: final_input_tokens,
                                        output_tokens: final_output_tokens,
                                        cost_microcents: reserved_spend,
                                    }))
                                    .await;
                                break;
                            }
                            Err(err) => {
                                egress_stream.cancel_sync();
                                let outcome = if matches!(err, EgressError::Canceled) {
                                    AttemptOutcome::Canceled {
                                        actual_spend_microcents: reserved_spend,
                                    }
                                } else {
                                    AttemptOutcome::UnknownAfterSend
                                };
                                let _ = admission.reconcile_attempt(attempt_id, outcome).await;
                                let _ = item_tx.try_send(StreamItem::Error(map_egress_err(err)));
                                break;
                            }
                        }
                    }
                }
            }
        });

        Ok(OpenedInferenceStream {
            rx: item_rx,
            cancel,
            max_chunk_bytes: DEFAULT_MAX_STREAM_CHUNK_BYTES,
        })
    }
}

/// Where each tenant's accounts are: the database a requester's account is
/// read from is the one of the tenant the inference runs for (ADR-0022).
pub trait TenantAccountDatabases: Send + Sync {
    /// The database holding the accounts of `tenant_id`, or `None` when the
    /// tenant has none, in which case its requesters are not resolved.
    fn account_db(&self, tenant_id: &TenantId) -> Option<ActorRef<DbActor>>;
}

/// One database holding the accounts of every tenant.
impl TenantAccountDatabases for ActorRef<DbActor> {
    fn account_db(&self, _tenant_id: &TenantId) -> Option<ActorRef<DbActor>> {
        Some(self.clone())
    }
}

/// Each tenant's accounts on its own runtime's database. Holds the state
/// weakly: the state owns the host that owns this resolver.
struct RuntimeAccountDatabases(std::sync::Weak<crate::server::AppState>);

impl TenantAccountDatabases for RuntimeAccountDatabases {
    fn account_db(&self, tenant_id: &TenantId) -> Option<ActorRef<DbActor>> {
        self.0
            .upgrade()?
            .tenant_runtime(tenant_id)
            .map(|runtime| runtime.db.global_actor().clone())
    }
}

/// Production [`BrokerCredentialResolver`] resolving canonical requester
/// accounts from the database of their tenant and active tenant/member
/// credentials from [`BrokerCustodyService`].
pub struct ServerBrokerCredentialResolver {
    accounts: Arc<dyn TenantAccountDatabases>,
    custody: Arc<BrokerCustodyService>,
    tenants: Arc<dyn TenantInferencePolicySource>,
    member_invocations: RwLock<HashMap<(TenantId, AccountId, String), SignedInferenceInvocation>>,
}

impl ServerBrokerCredentialResolver {
    /// Construct a resolver reading requester accounts from `accounts` and
    /// credentials from `custody`. `tenants` names the account domain a
    /// tenant's requesters must be at.
    pub fn new(
        accounts: Arc<dyn TenantAccountDatabases>,
        custody: Arc<BrokerCustodyService>,
        tenants: Arc<dyn TenantInferencePolicySource>,
    ) -> Self {
        Self {
            accounts,
            custody,
            tenants,
            member_invocations: RwLock::new(HashMap::new()),
        }
    }

    /// Registers a single-use device-signed member invocation for
    /// `(tenant_id, account_id, provider)` so the next member-funded request
    /// consumes it for admission verification.
    pub async fn register_member_invocation(
        &self,
        tenant_id: TenantId,
        account_id: AccountId,
        provider: impl Into<String>,
        invocation: SignedInferenceInvocation,
    ) {
        let key = (tenant_id, account_id, provider.into().to_ascii_lowercase());
        self.member_invocations
            .write()
            .await
            .insert(key, invocation);
    }

    async fn find_active_envelopes(
        &self,
        tenant_id: &TenantId,
        provider: &str,
        expected_account: Option<AccountId>,
    ) -> Result<Vec<StoredEnvelopeRecord>, HostInferenceError> {
        let ledger = self.custody.ledger();
        if ledger
            .is_destroyed(DestructionTargetKind::Tenant, tenant_id, tenant_id.as_str())
            .await
            .map_err(|_| {
                HostInferenceError::new(
                    HostInferenceErrorCode::TemporaryFailure,
                    "failed to verify tenant custody state",
                )
            })?
        {
            return Err(HostInferenceError::new(
                HostInferenceErrorCode::Denied,
                "tenant credential custody is destroyed",
            ));
        }

        let envelopes = ledger
            .list_envelopes_for_tenant(tenant_id)
            .await
            .map_err(|_| {
                HostInferenceError::new(
                    HostInferenceErrorCode::TemporaryFailure,
                    "failed to query enrolled broker credentials",
                )
            })?;

        let mut active = Vec::new();
        for env in envelopes {
            if env.account_id != expected_account || !env.provider.eq_ignore_ascii_case(provider) {
                continue;
            }
            let destroyed = ledger
                .is_destroyed(
                    DestructionTargetKind::Credential,
                    tenant_id,
                    &env.credential_id.to_string(),
                )
                .await
                .map_err(|_| {
                    HostInferenceError::new(
                        HostInferenceErrorCode::TemporaryFailure,
                        "failed to check credential destruction state",
                    )
                })?;
            if !destroyed {
                active.push(env);
            }
        }
        Ok(active)
    }
}

#[async_trait]
impl BrokerCredentialResolver for ServerBrokerCredentialResolver {
    async fn resolve_requester_account(
        &self,
        tenant_id: &TenantId,
        requester: &BareJid,
    ) -> Result<(AccountId, AuthProvenance), HostInferenceError> {
        let Some(account_domain) = self.tenants.account_domain(tenant_id) else {
            return Err(HostInferenceError::new(
                HostInferenceErrorCode::Denied,
                "tenant is not active",
            ));
        };
        if requester.domain().as_str() != account_domain.as_str() {
            return Err(HostInferenceError::new(
                HostInferenceErrorCode::Denied,
                "requester does not belong to the tenant",
            ));
        }
        // The requester's account is on its tenant's own database.
        let Some(db_actor) = self.accounts.account_db(tenant_id) else {
            return Err(HostInferenceError::new(
                HostInferenceErrorCode::TemporaryFailure,
                "no account database for the tenant",
            ));
        };
        let row = db_actor
            .ask(DbQueryOne {
                sql: "SELECT account_id FROM users WHERE tenant_id = ? AND jid = ? LIMIT 1"
                    .to_owned(),
                params: vec![
                    crate::db::Value::from(account_domain.as_str().to_owned()),
                    crate::db::Value::from(requester.to_string()),
                ],
            })
            .await
            .map_err(|_| {
                HostInferenceError::new(
                    HostInferenceErrorCode::TemporaryFailure,
                    "failed to resolve canonical account_id for requester",
                )
            })?;
        let Some(row) = row else {
            return Err(HostInferenceError::new(
                HostInferenceErrorCode::Denied,
                "requester account record not found",
            ));
        };
        let raw_account = row_value(&row, 0)
            .and_then(ValueExt::as_optional_string)
            .map_err(|_| {
                HostInferenceError::new(
                    HostInferenceErrorCode::Denied,
                    "invalid requester account_id column",
                )
            })?
            .ok_or_else(|| {
                HostInferenceError::new(
                    HostInferenceErrorCode::Denied,
                    "requester account_id is not populated",
                )
            })?;
        let uuid = Uuid::parse_str(raw_account.trim()).map_err(|_| {
            HostInferenceError::new(
                HostInferenceErrorCode::Denied,
                "requester account_id is not a valid UUID",
            )
        })?;
        Ok((AccountId::from_uuid(uuid), AuthProvenance::ExternalIdp))
    }

    async fn resolve_tenant_credential(
        &self,
        tenant_id: &TenantId,
        provider: &str,
        credential_name: &str,
    ) -> Result<Uuid, HostInferenceError> {
        let active = self
            .find_active_envelopes(tenant_id, provider, None)
            .await?;
        if let Ok(requested_id) = Uuid::parse_str(credential_name.trim()) {
            if let Some(found) = active.iter().find(|env| env.credential_id == requested_id) {
                return Ok(found.credential_id);
            }
            return Err(HostInferenceError::new(
                HostInferenceErrorCode::Denied,
                "requested tenant broker credential is not enrolled for provider",
            ));
        }
        active
            .into_iter()
            .max_by_key(|env| (env.created_at_ms, env.version, env.credential_id))
            .map(|env| env.credential_id)
            .ok_or_else(|| {
                HostInferenceError::new(
                    HostInferenceErrorCode::Denied,
                    "no enrolled tenant broker credential configured for provider",
                )
            })
    }

    async fn resolve_member_invocation(
        &self,
        tenant_id: &TenantId,
        context: &InvocationContext,
        provider: &str,
    ) -> Result<(AccountId, Uuid, SignedInferenceInvocation), HostInferenceError> {
        let Some(requester) = context.requester.as_ref() else {
            return Err(HostInferenceError::new(
                HostInferenceErrorCode::Denied,
                "member broker credential requires an authenticated requester",
            ));
        };
        let (account_id, _provenance) =
            self.resolve_requester_account(tenant_id, requester).await?;
        let retired = self
            .custody
            .ledger()
            .is_account_retired(tenant_id, account_id)
            .await
            .map_err(|_| {
                HostInferenceError::new(
                    HostInferenceErrorCode::TemporaryFailure,
                    "failed to check member account retirement state",
                )
            })?;
        if retired {
            return Err(HostInferenceError::new(
                HostInferenceErrorCode::Denied,
                "requester account is retired",
            ));
        }

        let active = self
            .find_active_envelopes(tenant_id, provider, Some(account_id))
            .await?;
        let cred = active
            .into_iter()
            .max_by_key(|env| (env.created_at_ms, env.version, env.credential_id))
            .ok_or_else(|| {
                HostInferenceError::new(
                    HostInferenceErrorCode::Denied,
                    "no enrolled member broker credential configured for provider",
                )
            })?;

        let key = (tenant_id.clone(), account_id, provider.to_ascii_lowercase());
        let signed = self
            .member_invocations
            .write()
            .await
            .remove(&key)
            .ok_or_else(|| {
                HostInferenceError::new(
                    HostInferenceErrorCode::Denied,
                    "device-signed invocation is required for enrolled member credential",
                )
            })?;
        Ok((account_id, cred.credential_id, signed))
    }
}

/// Handles produced when wiring the startup broker inference host.
pub struct StartupBrokerHandles {
    pub inference_host: Arc<dyn ExtensionInferenceHost>,
    pub custody: Arc<BrokerCustodyService>,
    pub resolver: Arc<ServerBrokerCredentialResolver>,
    pub permission_backend: Arc<dyn PermissionBackend>,
}

/// Construct a broker [`KmsProvider`] from [`BrokerKmsProviderConfig`].
pub fn build_kms_provider(
    config: &BrokerKmsProviderConfig,
) -> anyhow::Result<Arc<dyn KmsProvider>> {
    match config {
        BrokerKmsProviderConfig::Local => Ok(Arc::new(LocalKmsProvider::new())),
        BrokerKmsProviderConfig::Scaleway(scw) => {
            let provider = ScalewayKmsProvider::new(scw.clone())
                .map_err(|err| anyhow::anyhow!("failed to initialize Scaleway KMS: {err}"))?;
            Ok(Arc::new(provider))
        }
        BrokerKmsProviderConfig::Vault(vault) => {
            let provider = VaultTransitKmsProvider::new(vault.clone())
                .map_err(|err| anyhow::anyhow!("failed to initialize Vault Transit KMS: {err}"))?;
            Ok(Arc::new(provider))
        }
    }
}

/// Build and arm a config-driven [`StartupBrokerHandles`] using the configured
/// KMS provider (`scaleway` | `vault` | `local`), persistent Turso custody /
/// destruction / admission ledgers when `WADDLE_BROKER_DATA_DIR` (or
/// `WADDLE_BROKER_ADMISSION_DB`) is configured, and the shared OpenFGA /
/// permission backend.
pub async fn build_broker_runtime_from_config(
    accounts: Arc<dyn TenantAccountDatabases>,
    xmpp_domain: &str,
    broker_config: &BrokerRuntimeConfig,
    shared_permission_backend: Option<Arc<dyn PermissionBackend>>,
    tenants: Arc<dyn TenantInferencePolicySource>,
    disclosure_emitter: Arc<dyn RoomDisclosureEmitter>,
    shutdown: tokio_util::sync::CancellationToken,
) -> anyhow::Result<Option<StartupBrokerHandles>> {
    if !broker_config.enabled {
        info!("Broker inference host disabled via WADDLE_BROKER_ENABLED=false");
        return Ok(None);
    }

    let trust_domain = xmpp_domain.to_ascii_lowercase();
    let spiffe_raw = broker_config
        .cell_spiffe_id
        .clone()
        .unwrap_or_else(|| format!("spiffe://{trust_domain}/ns/cells/sa/shared-pool"));
    let spiffe_id = SpiffeId::parse(&spiffe_raw)
        .map_err(|err| anyhow::anyhow!("invalid cell SPIFFE ID {spiffe_raw:?}: {err}"))?;
    let keypair = HolderKeypair::generate()
        .map_err(|err| anyhow::anyhow!("failed to generate cell holder keypair: {err}"))?;
    let channel_binding: [u8; TLS_EXPORTER_CHANNEL_BINDING_LEN] = rand::random();
    let holder = keypair.sign_channel_binding(&spiffe_id, &channel_binding);

    let custody_ledger: Arc<dyn DestructionLedgerStore> =
        if let Some((custody_path, destruction_path)) =
            broker_config.resolved_custody_ledger_paths()
        {
            info!(
                custody_db = %custody_path.display(),
                destruction_ledger_db = %destruction_path.display(),
                "Opening persistent Turso broker custody and destruction ledgers"
            );
            Arc::new(TursoLedgerStore::open_split(&custody_path, &destruction_path).await?)
        } else {
            // No persistent path is configured: keep the ledgers in a
            // process-lifetime scratch directory of the system temp dir.
            let scratch = tempfile::Builder::new()
                .prefix("waddle-broker-ledger-")
                .tempdir()?
                .keep();
            Arc::new(
                TursoLedgerStore::open_split(
                    &scratch.join("custody.db"),
                    &scratch.join("destruction.db"),
                )
                .await?,
            )
        };

    let kms = build_kms_provider(&broker_config.kms)?;
    info!(
        kms_provider = broker_config.kms.provider_name(),
        "Configured broker KMS provider"
    );
    let hierarchy = Arc::new(KeyHierarchyService::new(trust_domain.clone(), kms));
    let custody = Arc::new(BrokerCustodyService::new(hierarchy, custody_ledger).await?);
    let egress = Arc::new(BrokerEgressClient::new(
        EgressProfileRegistry::new(),
        Arc::clone(&custody),
    ));
    let resolver = Arc::new(ServerBrokerCredentialResolver::new(
        accounts,
        Arc::clone(&custody),
        Arc::clone(&tenants),
    ));
    let permission_backend: Arc<dyn PermissionBackend> = shared_permission_backend
        .unwrap_or_else(|| Arc::new(LocalPermissionBackend::new(AuthzCallerRole::Broker)));

    let config = BrokerExtensionInferenceHostConfig {
        trust_domain,
        holder,
        peer_spiffe_id: spiffe_id,
        channel_binding,
        default_budget: BudgetLimits {
            max_input_tokens: 16_384,
            max_output_tokens: 4_096,
            max_spend_microcents: 100_000,
            max_steps: 8,
        },
        default_deployment: "default".to_owned(),
        default_reserved_spend_microcents: 0,
    };

    let wiring = HostWiring {
        egress,
        resolver: Arc::clone(&resolver) as Arc<dyn BrokerCredentialResolver>,
        permission_backend: Arc::clone(&permission_backend),
        tenants,
        disclosure_emitter,
    };
    let inference_host = if let Some(admission_path) = broker_config.resolved_admission_db_path() {
        info!(
            admission_db = %admission_path.display(),
            "Opening persistent Turso broker admission ledger"
        );
        let ledger = Arc::new(TursoAdmissionLedgerStore::open(admission_path).await?);
        build_host_with_ledger(config, ledger, wiring, shutdown).await?
    } else {
        let scratch = tempfile::Builder::new()
            .prefix("waddle-broker-admission-")
            .tempdir()?
            .keep();
        let ledger = Arc::new(TursoAdmissionLedgerStore::open(scratch.join("admission.db")).await?);
        build_host_with_ledger(config, ledger, wiring, shutdown).await?
    };

    Ok(Some(StartupBrokerHandles {
        inference_host,
        custody,
        resolver,
        permission_backend,
    }))
}

/// Build and arm the startup [`BrokerExtensionInferenceHost`] bound to the
/// cell's ephemeral SPIFFE/tls-exporter holder identity and configured broker
/// ledgers, KMS, and permission backend.
pub(crate) async fn build_startup_extension_inference_host(
    websocket_state: &Arc<WebSocketState>,
    xmpp_domain: &str,
    broker_config: &BrokerRuntimeConfig,
) -> anyhow::Result<Option<StartupBrokerHandles>> {
    let accounts: Arc<dyn TenantAccountDatabases> = Arc::new(RuntimeAccountDatabases(
        Arc::downgrade(&websocket_state.deps.app_state),
    ));
    let shared_permission_backend = websocket_state
        .deps
        .app_state
        .broker_permission_backend
        .clone();
    let disclosure_emitter: Arc<dyn RoomDisclosureEmitter> = Arc::new(
        ServerRoomDisclosureEmitter::new(Arc::clone(websocket_state)),
    );
    let shutdown = websocket_state.deps.shutdown.stop_token();
    let tenants: Arc<dyn TenantInferencePolicySource> =
        Arc::new(RoutingTenantInferencePolicySource::new(Arc::clone(
            &websocket_state.deps.app_state.tenant_resolver,
        )));
    build_broker_runtime_from_config(
        accounts,
        xmpp_domain,
        broker_config,
        shared_permission_backend,
        tenants,
        disclosure_emitter,
        shutdown,
    )
    .await
}

/// The collaborators a startup [`BrokerExtensionInferenceHost`] is built from.
struct HostWiring {
    egress: Arc<BrokerEgressClient>,
    resolver: Arc<dyn BrokerCredentialResolver>,
    permission_backend: Arc<dyn PermissionBackend>,
    tenants: Arc<dyn TenantInferencePolicySource>,
    disclosure_emitter: Arc<dyn RoomDisclosureEmitter>,
}

async fn build_host_with_ledger<L>(
    config: BrokerExtensionInferenceHostConfig,
    ledger: Arc<L>,
    wiring: HostWiring,
    shutdown: tokio_util::sync::CancellationToken,
) -> anyhow::Result<Arc<dyn ExtensionInferenceHost>>
where
    L: AdmissionLedgerStore + ReplicaFenceStore + Send + Sync + 'static,
{
    let replica_fence = Arc::new(BrokerReplicaFence::new(
        Uuid::new_v4(),
        Arc::clone(&ledger) as Arc<dyn ReplicaFenceStore>,
        Arc::new(SystemBootClock),
    ));
    replica_fence.tick_once().await?;
    let fence_loop = Arc::clone(&replica_fence);
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(BROKER_FENCE_TICK);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                () = shutdown.cancelled() => {
                    let _ = fence_loop.release().await;
                    break;
                }
                _ = interval.tick() => {
                    if fence_loop.tick_once().await.is_err() {
                        break;
                    }
                }
            }
        }
    });

    let admission = Arc::new(BrokerAdmissionService::new(
        "broker-cell-inference",
        ledger,
        wiring.permission_backend,
        Arc::new(DeviceKeyRegistry::new()),
        replica_fence,
        TraceRecorder::new(),
    ));
    Ok(Arc::new(
        BrokerExtensionInferenceHost::new(
            config,
            admission,
            wiring.egress,
            wiring.resolver,
            wiring.tenants,
        )
        .with_disclosure_emitter(wiring.disclosure_emitter),
    ))
}

#[derive(Default)]
struct StreamUsageAccumulator {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
}

impl StreamUsageAccumulator {
    fn ingest(&mut self, buf: &mut Vec<u8>, bytes: &[u8]) {
        const MAX_LINE_BUF: usize = 64 * 1024;
        buf.extend_from_slice(bytes);
        if buf.len() > MAX_LINE_BUF {
            let drain_to = buf.len() - MAX_LINE_BUF;
            buf.drain(..drain_to);
        }
        while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = buf.drain(..=pos).collect();
            self.parse_sse_line(&line);
        }
    }

    fn finish(&mut self, buf: &mut Vec<u8>) {
        if !buf.is_empty() {
            let tail = std::mem::take(buf);
            self.parse_sse_line(&tail);
        }
    }

    fn parse_sse_line(&mut self, raw: &[u8]) {
        let Ok(text) = std::str::from_utf8(raw) else {
            return;
        };
        let Some(data) = text.trim().strip_prefix("data:") else {
            return;
        };
        let payload = data.trim();
        if payload.is_empty() || payload == "[DONE]" {
            return;
        }
        let Ok(val) = serde_json::from_str::<Value>(payload) else {
            return;
        };
        let Some(usage) = val.get("usage").and_then(Value::as_object) else {
            return;
        };
        if let Some(input) = usage
            .get("prompt_tokens")
            .or_else(|| usage.get("input_tokens"))
            .and_then(Value::as_u64)
        {
            self.input_tokens = Some(input);
        }
        if let Some(output) = usage
            .get("completion_tokens")
            .or_else(|| usage.get("output_tokens"))
            .and_then(Value::as_u64)
        {
            self.output_tokens = Some(output);
        }
    }
}

fn estimate_input_tokens(messages: &[HostInferenceMessage]) -> u64 {
    let chars: usize = messages
        .iter()
        .map(|m| {
            m.role
                .chars()
                .count()
                .saturating_add(m.content.chars().count())
        })
        .sum();
    if chars == 0 {
        0
    } else {
        u64::try_from(chars.div_ceil(4).max(1)).unwrap_or(u64::MAX)
    }
}

fn pre_stream_error_outcome(err: &EgressError, reserved_spend: u64) -> AttemptOutcome {
    match err {
        EgressError::Profile(_)
        | EgressError::BindingMismatch(_)
        | EgressError::ZeroDataRetentionRequired
        | EgressError::RequestTooLarge { .. }
        | EgressError::Ssrf(_)
        | EgressError::Custody(_)
        | EgressError::SpendCapExceeded { .. }
        | EgressError::ConcurrencyExhausted
        | EgressError::RedirectBlocked { .. } => AttemptOutcome::FailedBeforeSend,
        EgressError::Canceled => AttemptOutcome::Canceled {
            actual_spend_microcents: reserved_spend,
        },
        EgressError::Timeout
        | EgressError::ResponseTooLarge { .. }
        | EgressError::ChunkTooLarge { .. }
        | EgressError::UpstreamStatus { .. }
        | EgressError::MalformedUpstreamResponse
        | EgressError::TransportFailed => AttemptOutcome::UnknownAfterSend,
    }
}

fn random_nonce32() -> [u8; 32] {
    let mut out = [0u8; 32];
    out[..16].copy_from_slice(Uuid::new_v4().as_bytes());
    out[16..].copy_from_slice(Uuid::new_v4().as_bytes());
    out
}

fn sha256_digest(bytes: &[u8]) -> [u8; 32] {
    let out = Sha256::digest(bytes);
    let mut arr = [0u8; 32];
    arr.copy_from_slice(&out);
    arr
}

fn map_egress_err(err: EgressError) -> HostInferenceError {
    match err {
        EgressError::Profile(_)
        | EgressError::BindingMismatch(_)
        | EgressError::RequestTooLarge { .. } => {
            HostInferenceError::new(HostInferenceErrorCode::InvalidRequest, err.to_string())
        }
        EgressError::Ssrf(_)
        | EgressError::Custody(_)
        | EgressError::SpendCapExceeded { .. }
        | EgressError::ZeroDataRetentionRequired => {
            HostInferenceError::new(HostInferenceErrorCode::Denied, err.to_string())
        }
        EgressError::ConcurrencyExhausted => {
            HostInferenceError::new(HostInferenceErrorCode::RateLimited, err.to_string())
        }
        EgressError::Canceled => {
            HostInferenceError::new(HostInferenceErrorCode::Canceled, err.to_string())
        }
        EgressError::ChunkTooLarge { .. } => {
            HostInferenceError::new(HostInferenceErrorCode::ChunkLimitExceeded, err.to_string())
        }
        EgressError::Timeout
        | EgressError::ResponseTooLarge { .. }
        | EgressError::RedirectBlocked { .. }
        | EgressError::UpstreamStatus { .. }
        | EgressError::MalformedUpstreamResponse
        | EgressError::TransportFailed => {
            HostInferenceError::new(HostInferenceErrorCode::TemporaryFailure, err.to_string())
        }
    }
}
