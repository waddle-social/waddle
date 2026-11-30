use super::{
    ActorRef, ArchiveIdRewrite, BlockingStorage, ConnectionRegistry, FullJid,
    InMemorySmSessionRegistry, InboundEvent, InboxStorage, MamStorage, RoomRegistryActor,
    StanzaDispatcher, WebSocketState,
};
#[cfg(feature = "clustering")]
use crate::clustering::route_bridge::RemoteResourceOriginSnapshot;
use crate::ingress::append_authority::AppendAuthority;
use crate::ingress::append_authority::AppendAuthorityRejection;
use crate::ingress::nested::HostFrameConsumer;
use crate::ingress::DispatchProbeBudget;
use crate::ingress::EffectReceiptKey;
use crate::ingress::IngressEffectCapture;
use crate::ingress_uow::IngressUnitOfWork;
use crate::server::extension_bot::RESOURCE;
use crate::server::routes::websocket::ResolvedPrincipal;
use std::sync::Arc;
use waddle_xmpp::ingress::IngressEffectIntent;
use waddle_xmpp::protocol::TimerId;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DeliveryExecutionContext {
    Live,
    MaintenanceRecovery,
    MaintenanceTerminalization,
    StreamRetirement,
}

impl From<DeliveryExecutionContext>
    for waddle_xmpp::telemetry::attributes::IngressEffectExecutionPhase
{
    fn from(context: DeliveryExecutionContext) -> Self {
        match context {
            DeliveryExecutionContext::Live => Self::Live,
            DeliveryExecutionContext::MaintenanceRecovery => Self::MaintenanceRecovery,
            DeliveryExecutionContext::MaintenanceTerminalization => {
                Self::MaintenanceTerminalization
            }
            DeliveryExecutionContext::StreamRetirement => Self::StreamRetirement,
        }
    }
}

/// Per-stanza origin provenance needed to build an ordered-relay envelope.
///
/// Client-originated stanzas use their live SM stream when available so
/// XEP-0198 handled-count completion can be deferred until relay handoff
/// settles. Non-SM bound sessions and server-generated side routes use their
/// locally owned entity claim as ordered-relay provenance.
#[cfg(feature = "clustering")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OrderedRelayRouteOriginKind {
    SmSession(waddle_xmpp::pending_delivery::SmSessionId),
    Entity(waddle_xmpp::ownership::Entity),
    RemoteResource(RemoteResourceOriginSnapshot),
}

#[derive(Clone, Debug)]
pub struct OrderedRelayRouteOrigin {
    #[cfg(feature = "clustering")]
    pub kind: OrderedRelayRouteOriginKind,
    #[cfg(feature = "clustering")]
    pub sender_entity: waddle_xmpp::ownership::Entity,
    #[cfg(feature = "clustering")]
    pub inbound_sequence: u32,
    #[cfg(feature = "clustering")]
    pub handoff: Option<super::handoff::OrderedRelayHandoffHandle>,
}

#[cfg(feature = "clustering")]
impl OrderedRelayRouteOrigin {
    pub(crate) fn room(room: &jid::BareJid) -> Self {
        let entity = waddle_xmpp::ownership::Entity::new(
            waddle_xmpp::ownership::EntityType::RoomActor,
            room.to_string(),
        );
        Self {
            kind: OrderedRelayRouteOriginKind::Entity(entity.clone()),
            sender_entity: entity,
            inbound_sequence: 0,
            handoff: None,
        }
    }
}

/// Outcome of interpreting a batch of [`OutboundEvent`]s.
///
/// The WebSocket transport uses `frames` to decide what to write back to
/// the client. `close` signals the main loop should drop the connection.
/// `feedback` carries [`InboundEvent`] callback completions the state
/// machine must consume to resume parked dispatches (XEP-0359
/// rich-target lookup, link enrichment). The caller is responsible for
/// pumping `feedback` back through `state_machine.handle(...)` until
/// the resulting outcome's `feedback` drains — see #229 PR9 cutover.
#[derive(Debug, Default)]
pub struct InterpretOutcome {
    /// Serialized XML frames to write to the transport, in order.
    pub frames: Vec<String>,
    /// Set to true when the state machine asked us to close the transport.
    pub close: bool,
    /// Async-callback completions to feed back to the state machine.
    pub feedback: Vec<InboundEvent>,
    /// Number of [`OutboundEvent::SendKeepaliveProbe`] effects in the
    /// batch (RFC 7395 §3.8 / issue #1090). Probes are transport
    /// control frames with no XML form, so they ride the outcome as a
    /// count and the adapter maps each to its native frame (WS
    /// `Ping`). In practice this is 0 or 1 per tick.
    pub keepalive_probes: u32,
    /// Timer effects ([`OutboundEvent::SetTimer`] /
    /// [`OutboundEvent::CancelTimer`]) for the adapter's
    /// connection-local timer wheel. Only the transport adapter owns a
    /// clock; the interpreter just relays the typed commands.
    pub timer_commands: Vec<TimerCommand>,
    /// XEP-0359 archive-id rewrites accumulated while interpreting the
    /// batch. The interpreter
    /// already applies these to later events in the same batch; the
    /// shared fan-out recipient pass (#1106) also needs them for the
    /// wire stanza it extracts BEFORE interpreting, so live/MAM id
    /// parity holds under origin-id retries.
    pub(crate) archive_id_rewrites: Vec<ArchiveIdRewrite>,
    /// Count of [`OutboundEvent::RouteToConnection`] events that reached the
    /// final interpreter boundary for this batch. `dispatch_to_room` uses this
    /// to capture room fanout only when routing actually survived later
    /// archive/subject suppression.
    pub(crate) route_to_connection_events: u32,
}

/// Typed timer instruction relayed from the state machine to the
/// transport adapter's timer wheel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimerCommand {
    /// Arm (or re-arm, replacing any existing deadline for `id`) a
    /// one-shot timer that feeds `InboundEvent::Tick(id)` back into
    /// the state machine after `duration_ms`.
    Set { id: TimerId, duration_ms: u64 },
    /// Disarm the timer for `id`; a no-op when none is pending.
    Cancel(TimerId),
}

/// Recorded direct-route obligation identity, completed with a resource at append time.
#[derive(Clone, Debug)]
pub struct SmIngressAppendContext {
    pub message_key: waddle_xmpp::ingress::MessageKey,
    pub receipt: EffectReceiptKey,
    pub received_at: Option<chrono::DateTime<chrono::Utc>>,
    pub archive_positions: Vec<waddle_xmpp::stream_management::ArchiveDispatchPosition>,
    pub dispatch_stream: Option<waddle_xmpp::pending_delivery::SmSessionId>,
    /// Whether this identity is already proven against the canonical row.
    /// Not serialized; every constructor decides explicitly.
    pub(crate) authority: AppendAuthority,
}

impl SmIngressAppendContext {
    /// Resolve the canonical authority before the first action that trusts
    /// this context (#1790). Free for contexts minted or verified locally.
    pub(crate) async fn ensure_verified(
        &self,
        stanza: &waddle_xmpp::Stanza,
    ) -> Result<(), AppendAuthorityRejection> {
        self.authority.ensure_verified(stanza).await
    }

    pub(super) fn for_resource(
        &self,
        resource: &jid::FullJid,
    ) -> waddle_xmpp::stream_management::SmIngressAppendKey {
        waddle_xmpp::stream_management::SmIngressAppendKey {
            message_key: self.message_key,
            kind: waddle_xmpp::stream_management::SmIngressReceiptKind::from_storage(
                self.receipt.kind.to_storage(),
            ),
            semantic_identity_hash: self.receipt.semantic_identity_hash,
            resource: resource.clone(),
        }
    }
}

/// Typed transport ownership for copies settled by an extension host.
#[derive(Clone)]
pub enum HostOwnedResources {
    Sender(FullJid),
    /// The actor is constructed from the configured extensions domain. Every
    /// plugin actor on that domain with the same bot resource belongs to the host.
    ExtensionBots(FullJid),
}

impl HostOwnedResources {
    pub(super) fn sender(&self) -> &FullJid {
        match self {
            Self::Sender(sender) | Self::ExtensionBots(sender) => sender,
        }
    }

    pub(super) fn owns_configured_bot(target: &FullJid, state: &WebSocketState) -> bool {
        target.resource().as_str() == RESOURCE
            && state
                .deps
                .default_services
                .extension_bot(&jid::Jid::from(target.clone()))
                .is_some()
    }

    pub(super) fn owns(&self, target: &FullJid) -> bool {
        match self {
            Self::Sender(sender) => sender == target,
            Self::ExtensionBots(actor) => {
                target.node().is_some()
                    && target.domain() == actor.domain()
                    && target.resource() == actor.resource()
            }
        }
    }
}

/// Typed dependency context for the interpreter.
///
/// Grows as later migration steps add storage/actor handles
/// (`extensions`, etc.). Threading dependencies through one
/// struct rather than as loose function parameters keeps the call-site
/// churn small.
#[derive(Clone)]
pub struct Deps<'a> {
    /// Shared allowance for fair recheck rounds within one ingress pass.
    pub(crate) dispatch_probe_budget: Option<DispatchProbeBudget>,
    pub(crate) delivery_execution_context: DeliveryExecutionContext,
    /// Owned receipt context scoped to one recorded direct-route resource attempt.
    pub ingress_append_context: Option<SmIngressAppendContext>,
    /// Canonical authority of the current post-commit execution.
    pub(crate) ingress_delivery_uow: Option<IngressUnitOfWork>,
    /// Forced shutdown fence retained from the execution admission.
    pub(crate) ingress_delivery_stop: Option<tokio_util::sync::CancellationToken>,
    /// Resources whose planned frames are consumed by an extension host.
    pub host_sender: Option<HostOwnedResources>,
    /// Actual nested consumer, available only in its authority-owned host continuation.
    pub(crate) host_copy_consumer: Option<std::sync::Arc<HostFrameConsumer>>,
    /// Identity scoped to the current direct-routing invocation.
    pub direct_route_identity: Option<waddle_xmpp::ingress::EffectMessageIdentity>,
    pub effects: &'a dyn super::effects::EffectSink,
    pub connection_registry: &'a ConnectionRegistry,
    /// Actor-backed per-user registry (ADR-0017 Phase 1). Threaded so bare-JID
    /// routing selection (`route_to_connection`, Slice 1) can source its
    /// candidate set + RFC priority ranking from the actor, and so 1:1/DM
    /// delivery (`deliver_*_to_full`, Slice 2) can route through the actor's
    /// `TrySend*` with no DashMap send fallback. (The token-less
    /// [`OutboundEvent::UnregisterConnection`] interpreter arm is now a
    /// warn-only stub — it does NOT mirror into the actor tree; ownership-gated
    /// teardown mirrors via `mirror_unregister` at the connection sites
    /// instead.) `None` in unit tests that do not exercise live bare-JID
    /// delivery (selection then degrades to the offline/headless path);
    /// supplied in production via
    /// [`super::super::websocket::build_interpret_deps`].
    pub user_registry: Option<&'a ActorRef<waddle_xmpp::registry::UserRegistryActor>>,
    /// XEP-0198 stream-management session registry. Used to fan
    /// XEP-0280 carbons out to *detached but resumable* resources so
    /// briefly-disconnected secondary devices don't lose carbon
    /// history while resumable. `None` in unit tests that don't
    /// exercise SM behaviour.
    pub sm_session_registry: Option<&'a Arc<InMemorySmSessionRegistry>>,
    /// XEP-0313 MAM persistence backend. `None` in unit tests that
    /// don't exercise archive writes; production wiring (`iq.rs`)
    /// always supplies it.
    pub mam_storage: Option<&'a Arc<dyn MamStorage>>,
    /// Waddle inbox-projection backend. `None` in unit tests; always
    /// supplied in production.
    pub inbox_storage: Option<&'a Arc<dyn InboxStorage>>,
    /// Every tenant's extension runtime. A path that needs one takes the
    /// runtime of the tenant its authenticated context belongs to. `None`
    /// in unit tests that don't exercise extensions.
    pub extensions: Option<&'a Arc<crate::server::tenant_extensions::TenantExtensions>>,
    /// MUC room-registry actor. Used by the
    /// [`OutboundEvent::DispatchToRoom`] arm to look up the per-room
    /// actor and ask it for a frozen
    /// [`waddle_xmpp::muc::room_actor::RoomChainSnapshot`].
    pub room_registry: Option<&'a ActorRef<RoomRegistryActor>>,
    /// WebSocket route state. Used by the
    /// [`OutboundEvent::DispatchToRoom`] arm for the managed-room
    /// owner check (announcements room) and by
    /// [`OutboundEvent::ProjectGroupchatInbox`] for inbox upserts +
    /// XEP-0430 push fan-out. `None` in unit tests; always supplied
    /// in production via
    /// [`super::super::websocket::build_interpret_deps`].
    pub web_socket_state: Option<&'a WebSocketState>,
    /// The resolved authenticated principal of the connection that emitted
    /// the outbound events being interpreted, when one is available.
    ///
    /// Threaded through so the
    /// [`OutboundEvent::DispatchToRoom`] arm can perform the
    /// managed-room owner check (announcements room admits server
    /// owners only) without re-querying. `None` for unauthenticated
    /// flows (early connection lifecycle, unit tests).
    pub(crate) authenticated_principal: Option<ResolvedPrincipal<'a>>,
    /// The account domain of the tenant the interpreted events were
    /// emitted for: the connection's tenant for a connection's events, the
    /// default tenant otherwise. Whether an address is a local account is
    /// decided for every tenant of the process
    /// ([`Self::hosts_account_domain`]), never by this domain alone.
    pub local_domain: &'a str,
    /// XEP-0191 blocklist persistence backend. Used by the headless
    /// recipient-pass runner to seed a transient
    /// [`XmppStateMachine`]'s [`Blocklist`] for an offline local
    /// recipient. `None` in unit tests that don't exercise the
    /// offline-pass; production wiring always supplies it.
    pub blocking_storage: Option<&'a Arc<dyn BlockingStorage>>,
    /// Per-process [`StanzaDispatcher`] handle, cloned cheaply into
    /// each transient [`XmppStateMachine`] the headless
    /// recipient-pass runner constructs. `None` in unit tests that
    /// don't exercise the offline-pass.
    pub message_dispatcher: Option<&'a Arc<StanzaDispatcher>>,
    /// XEP-0160 offline-message storage backend (issue #209). Used by
    /// the [`OutboundEvent::QueueOfflineDelivery`] interpret arm to
    /// persist offline DM stanzas during the headless recipient pass.
    /// `None` in unit tests that don't exercise the offline-pass.
    pub pending_delivery_storage:
        Option<&'a Arc<dyn waddle_xmpp::pending_delivery::storage::PendingDeliveryStorage>>,
    /// Origin provenance for ordered cross-node routing. SM streams defer
    /// inbound handled-count completion until handoff settles; non-SM bound
    /// sessions and server-side routes use the locally owned entity claim.
    pub ordered_relay_origin: Option<OrderedRelayRouteOrigin>,
    /// SFU service handle (#1444). Used by the undeliverable-IQ bounce
    /// path to revoke the LiveKit join token the Jingle handler minted
    /// into a forwarded `session-initiate`/`session-accept` that then
    /// failed delivery. `None` in unit tests that don't exercise the
    /// call bounce path and in deployments without an SFU.
    pub sfu: Option<&'a dyn waddle_sfu::SfuService>,
    /// Typed, infallible capture handle for the shadow ingress seam.
    /// `None` on paths that are intentionally outside the message-ingress
    /// capture surface (tests, replay, IQ/presence).
    pub ingress_effect_capture: Option<IngressEffectCapture>,
}

impl<'a> Deps<'a> {
    /// Whether `address` is at a domain this deployment serves. An
    /// occupant or member at another server is not: its inbox, its devices
    /// and its read state are its own server's, so nothing is projected
    /// for it here. Fixtures without a WebSocket state serve every address.
    pub(crate) fn serves(&self, address: &jid::BareJid) -> bool {
        self.web_socket_state
            .is_none_or(|state| state.serves(address))
    }

    /// Whether `address` is an account of the tenant of `room`: a guest of
    /// another tenant of this process is a remote principal in `room`, as
    /// an occupant at another server is. Fixtures without a WebSocket state
    /// serve every address.
    pub(crate) fn room_tenant_serves(&self, room: &jid::BareJid, address: &jid::BareJid) -> bool {
        self.web_socket_state
            .is_none_or(|state| state.tenant_of(room).serves(address))
    }

    /// Whether `domain` is the account domain of a tenant this process
    /// hosts: an address there is a local account, whichever tenant it is
    /// of. Fixtures without a WebSocket state host [`Self::local_domain`]
    /// alone.
    pub(crate) fn hosts_account_domain(&self, domain: &jid::DomainRef) -> bool {
        match self.web_socket_state {
            Some(state) => state.hosts_account_domain(domain),
            None => domain.as_str() == self.local_domain,
        }
    }

    /// Whether `message` comes from an address at no tenant of this process.
    pub(crate) fn is_remote_sender(&self, message: &xmpp_parsers::message::Message) -> bool {
        match (self.web_socket_state, message.from.as_ref()) {
            (_, None) => false,
            (Some(state), Some(from)) => !state.serves_jid(from),
            (None, Some(_)) => crate::sm_promotion::is_remote_sender(message, self.local_domain),
        }
    }

    /// The account domain of the tenant `address` is at, for what is done
    /// on its behalf: [`Self::local_domain`] for an address at no tenant of
    /// this process.
    pub(crate) fn home_domain_of<'b>(&'b self, address: &'b jid::BareJid) -> &'b str {
        if self.hosts_account_domain(address.domain()) {
            address.domain().as_str()
        } else {
            self.local_domain
        }
    }

    pub(crate) fn owns_host_resource(&self, target: &FullJid) -> bool {
        self.host_sender
            .as_ref()
            .is_some_and(|host| host.owns(target))
            || self
                .web_socket_state
                .is_some_and(|state| HostOwnedResources::owns_configured_bot(target, state))
    }

    pub fn with_ordered_relay_origin(mut self, origin: Option<OrderedRelayRouteOrigin>) -> Self {
        self.ordered_relay_origin = origin;
        self
    }

    pub fn with_ingress_effect_capture(mut self, capture: Option<IngressEffectCapture>) -> Self {
        self.ingress_effect_capture = capture;
        self
    }

    pub fn capture_intent(&self, intent: IngressEffectIntent) {
        if let Some(capture) = self.ingress_effect_capture.as_ref() {
            capture.record_intent(intent);
        }
    }

    /// Build an immediate execution context with optional capabilities disabled.
    /// Callers attach the storage and actor handles required by their effects.
    pub fn new(connection_registry: &'a ConnectionRegistry, local_domain: &'a str) -> Self {
        Self {
            dispatch_probe_budget: None,
            delivery_execution_context: DeliveryExecutionContext::Live,
            effects: &super::effects::ImmediateSink,
            connection_registry,
            user_registry: None,
            sm_session_registry: None,
            mam_storage: None,
            inbox_storage: None,
            extensions: None,
            room_registry: None,
            web_socket_state: None,
            authenticated_principal: None,
            local_domain,
            blocking_storage: None,
            message_dispatcher: None,
            pending_delivery_storage: None,
            ordered_relay_origin: None,
            sfu: None,
            ingress_effect_capture: None,
            direct_route_identity: None,
            host_sender: None,
            host_copy_consumer: None,
            ingress_append_context: None,
            ingress_delivery_uow: None,
            ingress_delivery_stop: None,
        }
    }

    /// Test fixture with the conventional example domain and no optional handles.
    #[cfg(test)]
    pub fn registry_only(connection_registry: &'a ConnectionRegistry) -> Self {
        Self::new(connection_registry, "example.com")
    }

    /// Build a `Deps` with the connection registry AND the
    /// actor-authoritative `UserRegistryActor` — for unit tests that
    /// exercise bare-JID selection, which after ADR-0017 Phase 1 Slice 1
    /// reads resources from the actor tree (`route_to_connection`), not the
    /// DashMap. The registry must have the resources mirrored into it (see
    /// the test-side `register_into_both_tiers` helper).
    #[cfg(test)]
    pub fn registry_with_user_registry(
        connection_registry: &'a ConnectionRegistry,
        user_registry: &'a kameo::actor::ActorRef<waddle_xmpp::registry::UserRegistryActor>,
    ) -> Self {
        Self {
            dispatch_probe_budget: None,
            delivery_execution_context: DeliveryExecutionContext::Live,
            effects: &super::effects::ImmediateSink,
            connection_registry,
            user_registry: Some(user_registry),
            sm_session_registry: None,
            mam_storage: None,
            inbox_storage: None,
            extensions: None,
            room_registry: None,
            web_socket_state: None,
            authenticated_principal: None,
            local_domain: "example.com",
            blocking_storage: None,
            message_dispatcher: None,
            pending_delivery_storage: None,
            ordered_relay_origin: None,
            sfu: None,
            ingress_effect_capture: None,
            direct_route_identity: None,
            host_sender: None,
            host_copy_consumer: None,
            ingress_append_context: None,
            ingress_delivery_uow: None,
            ingress_delivery_stop: None,
        }
    }

    /// Build a `Deps` for unit tests that exercise the storage arms
    /// (`ArchiveDirect`, `ProjectInbox`). SM fan-out is left disabled
    /// so the carbon-detached path stays an independent test concern.
    #[cfg(test)]
    pub fn test_with_storage(
        connection_registry: &'a ConnectionRegistry,
        mam_storage: &'a Arc<dyn MamStorage>,
        inbox_storage: &'a Arc<dyn InboxStorage>,
    ) -> Self {
        Self {
            dispatch_probe_budget: None,
            delivery_execution_context: DeliveryExecutionContext::Live,
            effects: &super::effects::ImmediateSink,
            connection_registry,
            user_registry: None,
            sm_session_registry: None,
            mam_storage: Some(mam_storage),
            inbox_storage: Some(inbox_storage),
            extensions: None,
            room_registry: None,
            web_socket_state: None,
            authenticated_principal: None,
            local_domain: "example.com",
            blocking_storage: None,
            message_dispatcher: None,
            pending_delivery_storage: None,
            ordered_relay_origin: None,
            sfu: None,
            ingress_effect_capture: None,
            direct_route_identity: None,
            host_sender: None,
            host_copy_consumer: None,
            ingress_append_context: None,
            ingress_delivery_uow: None,
            ingress_delivery_stop: None,
        }
    }

    /// Build a `Deps` for unit tests that exercise the
    /// [`OutboundEvent::RequestEnrichment`] arm.
    #[cfg(test)]
    pub fn test_with_extensions(
        connection_registry: &'a ConnectionRegistry,
        extensions: &'a Arc<crate::server::tenant_extensions::TenantExtensions>,
    ) -> Self {
        Self {
            dispatch_probe_budget: None,
            delivery_execution_context: DeliveryExecutionContext::Live,
            effects: &super::effects::ImmediateSink,
            connection_registry,
            user_registry: None,
            sm_session_registry: None,
            mam_storage: None,
            inbox_storage: None,
            extensions: Some(extensions),
            room_registry: None,
            web_socket_state: None,
            authenticated_principal: None,
            local_domain: "example.com",
            blocking_storage: None,
            message_dispatcher: None,
            pending_delivery_storage: None,
            ordered_relay_origin: None,
            sfu: None,
            ingress_effect_capture: None,
            direct_route_identity: None,
            host_sender: None,
            host_copy_consumer: None,
            ingress_append_context: None,
            ingress_delivery_uow: None,
            ingress_delivery_stop: None,
        }
    }
}
