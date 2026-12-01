//! Typed Waddle extension framework, Wasm runtime, and extension management APIs.

#![warn(missing_docs, clippy::missing_errors_doc, clippy::missing_panics_doc)]
#![warn(clippy::fn_params_excessive_bools, clippy::must_use_candidate)]

pub mod actor;
pub mod config;
pub mod host_tools;
pub mod manager;
pub mod oci;
pub mod runtime;
pub mod types;

pub use config::{ExtensionConfig, ExtensionModuleConfig, RoomObservationConfig, RuntimeLimits};
pub use host_tools::{
    ArchivedMessage, ChannelSummary, DenyingExtensionHostTools, ExtensionHostTools,
    GetPresenceRequest, GetPresenceResponse, GetRosterRequest, GetRosterResponse, HostToolError,
    HostToolErrorCode, InvocationContext, ListChannelsRequest, ListChannelsResponse,
    ListRoomMembersRequest, ListRoomMembersResponse, ListSpacesRequest, ListSpacesResponse,
    MamQuery, MamQueryResponse, MamTarget, MessageMarkupKind, MessageMarkupSpan, MessageTarget,
    MucAffiliation, MucRole, PresenceAvailability, PresenceShow, PresenceState,
    PubSubGetItemsRequest, PubSubGetItemsResponse, PubSubStoredItem, RoomMember, RosterAsk,
    RosterEntry, RosterSubscription, SendMessageRequest, SendMessageResponse, SpaceSummary,
};
pub use manager::{ExtensionLoader, ExtensionManager, MessageExtensionOutcome, ObserverOutcome};
pub use types::{
    message_has_framework_envelope, ArtifactReference, CommandAction, CommandDescriptor,
    CommandInvocation, CommandNode, CommandScope, CommandSessionId, DataForm, DataFormField,
    DataFormType, DataFormValue, DetectedLink, DisplayText, ExtensionCapability, ExtensionEffect,
    ExtensionEnvelope, ExtensionEvent, ExtensionManifest, ExtensionPayload, ExtensionProfile,
    ExtensionResponse, ExtensionRouteDescriptor, ExtensionRouteScope, ExtensionRouteSurface,
    FormFieldOption, FormFieldType, FormFieldValue, FrameworkTypeError, FullJidValue,
    LaunchContext, LaunchDescriptor, LaunchId, LaunchToken, MessageEnrichment, PayloadNamespace,
    PayloadRoot, PayloadRule, PayloadSurface, PluginId, ProviderDeliveryId, ProviderEventType,
    ProviderField, ProviderFieldName, ProviderFieldNumber, ProviderFieldText, ProviderFieldValue,
    ProviderId, ProviderPayload, ProviderWebhook, PubSubItemId, PubSubNode, PubSubPublish,
    ReplyTarget, RoomJid, RouteId, StanzaId, ThreadId, Timestamp, UiActionId, Url, WaddleId,
    XmlAttribute, XmlElement, XmlNode, FRAMEWORK_NAMESPACE, INVOKE_COMMAND_NODE,
};

#[cfg(any(test, feature = "test-support"))]
pub mod observer_test_support;

pub use types::{
    ConfiguredRoomObserver, InvocationUsage, MessageRevision, ModelId, ObservationFailure,
    ObservationGeneration, ObservationSkip, OriginId, RoomMessageObserve, RoomMessageSource,
    RoomObservationOutcome, RoomObservationResult, RoomObservationScope,
    RoomObservationSubscription, Sha256Digest,
};
