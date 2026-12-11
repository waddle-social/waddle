//! Custom Resource Definition types, schema generation, and pure spec validation
//! for `WaddleServer` and `WaddleTenant` Kubernetes resources (`waddle.social/v1alpha1`).

mod canonical;
mod dependencies;
mod identifiers;
mod secrets;
mod server_config;
mod validation;
mod waddle_server;
mod waddle_tenant;

pub use canonical::{
    is_canonical_dns_name, is_canonical_federation_domain, is_canonical_localpart,
    TENANT_COMPONENT_PREFIXES, TENANT_S2S_COMPONENT_PREFIXES,
};
pub use dependencies::{
    AuthzBackendKind, AuthzSpec, BrokerKmsProviderKind, BrokerKmsSpec, BrokerSpec,
    CloudNativePgSource, ExtensionCapabilityGrant, ExtensionModuleSpec,
    ExtensionObservationScopeKind, ExtensionObservationScopeSpec, ExtensionRoomObservationSpec,
    ExtensionRuntimeLimitsSpec, ExtensionsSpec, ExternalPostgresSource, LocalObjectRef,
    OpenFgaDependencySpec, PostgresDependencySpec, PostgresSourceMode, RestrictedRuntimeRolesSpec,
    RestrictedRuntimeSpec, ScalewayKmsSpec, SecretKeyRef, StorageBackendKind, StorageSpec,
    TursoStorageSpec, VaultKmsSpec,
};
pub use identifiers::{
    ContentDigest, DeploymentUuid, GitSha, IdentifierParseError, ImageDigest, PgIdentifier,
    ResourceName, XmppDomain,
};
pub use secrets::{
    ApnsSecretMountSpec, EsoApiVersion, EsoDataMapping, EsoRemoteKeyRef, EsoRemoteRefs,
    ExternalSecretsSpec, ManagedExternalSecretSpec, SecretProviderMode, SecretStoreKind,
    SecretStoreRef, SecretsSpec, YoloSecretsSpec,
};
pub use server_config::{
    ClusteringSpec, DeploymentIdentitySpec, GatewayRefSpec, HttpProbeSpec, ImageSpec, IngressSpec,
    NetworkPolicySpec, PersistenceAccessMode, PersistenceSpec, PodAntiAffinitySpec,
    PodDisruptionBudgetSpec, ProbesSpec, PullPolicy, ResourceRequirementsSpec, ResourceSpec,
    S2sServiceType, S2sSpec, S3StorageSpec, ServerMode, ServiceSpec, ServiceType, ShutdownSpec,
    TelemetrySpec, UpdateStrategyKind, WsKeepaliveSpec, XmppSpec, SHUTDOWN_KILL_MARGIN_SECS,
    SHUTDOWN_RETIRE_BUDGET_SECS, SHUTDOWN_TERMINAL_SWEEP_BUDGET_SECS,
};
pub use validation::{validate_spec, ValidatedSpec, ValidationReport, ValidationViolation};
pub use waddle_server::{
    DependenciesStatus, DependencyHealthPhase, DependencyStatusSummary, ServerCallsSpec,
    WaddleServer, WaddleServerPhase, WaddleServerSpec, WaddleServerStatus,
};
pub use waddle_tenant::{
    first_shared_claim, tenant_claims, unresolved_admins, validate_tenant_calls_against_server,
    validate_tenant_ingress_against_server, validate_tenant_spec, ResolvedIngressMode,
    ResolvedTenantIngress, SfuCompanionState, SfuCompanionStatus, TenantAuthProvider,
    TenantAuthProviderKind, TenantAuthSpec, TenantCallsError, TenantCallsSpec,
    TenantDeletionPolicy, TenantDnsRecord, TenantDnsRecordManagement, TenantExtensionModuleSpec,
    TenantExtensionsSpec, TenantFederationSpec, TenantIngressError, TenantIngressMode,
    TenantIngressSpec, TenantPlacementMode, TenantPushSpec, TenantQuotasSpec, TenantRoomKind,
    TenantRoomPosting, TenantRoomSpec, TenantSecretRef, TenantSfuCompanions, TenantSfuKind,
    TenantSfuSpec, TenantValidationReport, TenantValidationViolation, WaddleTenant,
    WaddleTenantPhase, WaddleTenantSpec, WaddleTenantStatus, BUILTIN_RESERVED_SUBDOMAINS,
    TENANT_S2S_TLS_MOUNT_ROOT, TENANT_SECRETS_MOUNT_ROOT,
};
