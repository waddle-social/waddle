use kube::KubeSchema;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Reference to a key inside a Kubernetes `Secret` in the same namespace.
#[derive(KubeSchema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SecretKeyRef {
    /// Name of the Kubernetes `Secret` in the same namespace.
    #[x_kube(validation = "size(self) > 0")]
    pub name: String,
    /// Key inside the `Secret` data map.
    #[x_kube(validation = "size(self) > 0")]
    pub key: String,
}

/// Reference to a named Kubernetes object in the same namespace.
#[derive(KubeSchema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LocalObjectRef {
    /// Name of the referenced Kubernetes resource in the same namespace.
    #[schemars(length(max = 253))]
    #[x_kube(validation = "size(self) > 0")]
    pub name: String,
}

/// Storage backend kind for `WaddleServer`.
#[derive(JsonSchema, Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StorageBackendKind {
    /// Per-tenant embedded Turso/libSQL databases stored on local PVC/filesystem.
    #[default]
    Turso,
    /// External PostgreSQL database (CloudNativePG or External Secret).
    Postgres,
}

impl StorageBackendKind {
    /// Returns the lowercase wire value of the storage backend.
    #[must_use]
    pub const fn as_env_value(self) -> &'static str {
        match self {
            Self::Turso => "turso",
            Self::Postgres => "postgres",
        }
    }
}

/// Local Turso/libSQL storage settings (`WADDLE_TURSO_*`).
#[derive(KubeSchema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TursoStorageSpec {
    /// Directory storing per-tenant Turso databases (`WADDLE_TURSO_DATA_DIR`).
    #[serde(default = "default_turso_data_dir")]
    #[x_kube(validation = "size(self) > 0")]
    pub data_dir: String,
}

impl Default for TursoStorageSpec {
    fn default() -> Self {
        Self {
            data_dir: default_turso_data_dir(),
        }
    }
}

/// Pluggable storage backend configuration for `WaddleServer`.
#[derive(KubeSchema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[x_kube(
    cel,
    validation = "(self.backend == 'Turso' && !has(self.postgres)) || (self.backend == 'Postgres' && has(self.postgres) && !has(self.turso))"
)]
pub struct StorageSpec {
    /// Storage backend driver (`Turso` or `Postgres`).
    #[serde(default)]
    pub backend: StorageBackendKind,
    /// Turso storage settings when `backend` is `Turso`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turso: Option<TursoStorageSpec>,
    /// External PostgreSQL dependency when `backend` is `Postgres`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub postgres: Option<PostgresDependencySpec>,
}

/// Authorization backend kind for `WaddleServer`.
#[derive(JsonSchema, Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AuthzBackendKind {
    /// OpenFGA HTTP API (`WADDLE_AUTHZ_BACKEND=openfga`).
    #[default]
    OpenFga,
    /// SpiceDB gRPC API (`WADDLE_AUTHZ_BACKEND=spicedb`).
    SpiceDb,
}

impl AuthzBackendKind {
    /// Returns the lowercase wire value expected by `WADDLE_AUTHZ_BACKEND`.
    #[must_use]
    pub const fn as_env_value(self) -> &'static str {
        match self {
            Self::OpenFga => "openfga",
            Self::SpiceDb => "spicedb",
        }
    }
}

/// OpenFGA service dependency configuration (`WADDLE_OPENFGA_*`).
#[derive(KubeSchema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[x_kube(
    cel,
    validation = "!has(self.consistency) || self.consistency == 'higher_consistency' || self.consistency == 'minimize_latency'"
)]
pub struct OpenFgaDependencySpec {
    /// Name of the same-namespace Kubernetes `Service` exposing OpenFGA.
    #[x_kube(validation = "size(self) > 0")]
    pub service_name: String,
    /// HTTP port exposed by the OpenFGA Service (default `8080`).
    #[serde(default = "default_openfga_port")]
    pub port: u16,
    /// URI scheme (`http` or `https`, default `http`).
    #[serde(default = "default_http_scheme")]
    #[x_kube(validation = "self == 'http' || self == 'https'")]
    pub scheme: String,
    /// Optional same-namespace Secret key holding `WADDLE_OPENFGA_API_TOKEN`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_secret_ref: Option<SecretKeyRef>,
    /// OpenFGA read consistency (`higher_consistency` default or `minimize_latency`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consistency: Option<String>,
}

/// Pluggable authorization backend configuration for `WaddleServer`.
#[derive(KubeSchema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[x_kube(
    cel,
    validation = "(self.backend == 'OpenFga' && has(self.openfga) && !has(self.spicedb)) || (self.backend == 'SpiceDb' && has(self.spicedb) && !has(self.openfga))"
)]
pub struct AuthzSpec {
    /// Authorization backend driver (`OpenFga` or `SpiceDb`).
    #[serde(default)]
    pub backend: AuthzBackendKind,
    /// OpenFGA dependency when `backend` is `OpenFga`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openfga: Option<OpenFgaDependencySpec>,
    /// SpiceDB dependency when `backend` is `SpiceDb`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spicedb: Option<SpiceDbDependencySpec>,
}

/// KMS provider kind for the Waddle credential custody broker.
#[derive(JsonSchema, Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BrokerKmsProviderKind {
    /// Scaleway Key Manager (`WADDLE_BROKER_KMS_PROVIDER=scaleway`).
    #[default]
    Scaleway,
    /// HashiCorp Vault Transit (`WADDLE_BROKER_KMS_PROVIDER=vault`).
    Vault,
    /// Local ephemeral/dev KMS (`WADDLE_BROKER_KMS_PROVIDER=local`).
    Local,
}

impl BrokerKmsProviderKind {
    /// Returns the lowercase wire value expected by `WADDLE_BROKER_KMS_PROVIDER`.
    #[must_use]
    pub const fn as_env_value(self) -> &'static str {
        match self {
            Self::Scaleway => "scaleway",
            Self::Vault => "vault",
            Self::Local => "local",
        }
    }
}

/// Scaleway Key Manager configuration (`WADDLE_SCW_KMS_*`).
#[derive(KubeSchema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ScalewayKmsSpec {
    /// Scaleway API base URL (`WADDLE_SCW_KMS_BASE_URL`, default `https://api.scaleway.com`).
    #[serde(default = "default_scaleway_base_url")]
    #[x_kube(validation = "size(self) > 0")]
    pub base_url: String,
    /// Scaleway Key Manager region (`WADDLE_SCW_KMS_REGION`, default `fr-par`).
    #[serde(default = "default_scaleway_region")]
    #[x_kube(validation = "size(self) > 0")]
    pub region: String,
    /// Scaleway Project ID (`WADDLE_SCW_KMS_PROJECT_ID`).
    #[x_kube(validation = "size(self) > 0")]
    pub project_id: String,
    /// Same-namespace Secret key containing the Scaleway secret key (`WADDLE_SCW_KMS_AUTH_TOKEN`).
    pub auth_secret_ref: SecretKeyRef,
    /// Optional pre-provisioned Scaleway root key UUID (`WADDLE_SCW_KMS_ROOT_KEY_ID`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_key_id: Option<String>,
}

/// HashiCorp Vault Transit KMS configuration (`WADDLE_VAULT_*`).
#[derive(KubeSchema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct VaultKmsSpec {
    /// Vault API base URL (`WADDLE_VAULT_ADDR`).
    #[x_kube(validation = "size(self) > 0")]
    pub base_url: String,
    /// Vault transit mount path (`WADDLE_VAULT_TRANSIT_MOUNT`, default `transit`).
    #[serde(default = "default_vault_mount")]
    #[x_kube(validation = "size(self) > 0")]
    pub mount: String,
    /// Optional Vault namespace (`WADDLE_VAULT_NAMESPACE`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    /// Same-namespace Secret key containing the Vault token (`WADDLE_VAULT_TOKEN`).
    pub auth_secret_ref: SecretKeyRef,
}

/// KMS backend configuration for the credential custody broker.
#[derive(KubeSchema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[x_kube(
    cel,
    validation = "(self.provider == 'Scaleway' && has(self.scaleway) && !has(self.vault)) || (self.provider == 'Vault' && has(self.vault) && !has(self.scaleway)) || (self.provider == 'Local' && !has(self.scaleway) && !has(self.vault))"
)]
pub struct BrokerKmsSpec {
    /// KMS provider (`Scaleway`, `Vault`, or `Local`).
    #[serde(default)]
    pub provider: BrokerKmsProviderKind,
    /// Scaleway Key Manager settings when `provider` is `Scaleway`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scaleway: Option<ScalewayKmsSpec>,
    /// HashiCorp Vault Transit settings when `provider` is `Vault`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vault: Option<VaultKmsSpec>,
}

/// Credential custody and inference egress broker configuration (`WADDLE_BROKER_*`).
#[derive(KubeSchema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[x_kube(cel, validation = "!self.enabled || has(self.kms)")]
pub struct BrokerSpec {
    /// Enable the credential custody and inference egress broker (`WADDLE_BROKER_ENABLED`).
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Directory storing broker SQLite/Turso databases (`WADDLE_BROKER_DATA_DIR`).
    #[serde(default = "default_broker_data_dir")]
    #[x_kube(validation = "size(self) > 0")]
    pub data_dir: String,
    /// Optional explicit admission database path (`WADDLE_BROKER_ADMISSION_DB`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admission_db: Option<String>,
    /// KMS backend configuration (required when `enabled` is `true`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kms: Option<BrokerKmsSpec>,
    /// Optional SPIFFE ID identifying this cell (`WADDLE_CELL_SPIFFE_ID`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cell_spiffe_id: Option<String>,
}

/// Waddle server extension runtime configuration, rendered into `WADDLE_EXTENSIONS_JSON`.
///
/// Mirrors the Helm chart's `extensions` values. Modules are immutable OCI artifacts pinned
/// by digest; the server pulls and verifies each one into `cacheDir` at startup, so the
/// operator adds no volumes, init containers or image layers. The cache directory lives on
/// the server's persistence mount (a PVC or an `emptyDir`), which is always writable.
#[derive(KubeSchema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[x_kube(
    validation = "!has(self.modules) || self.modules.all(m, self.modules.exists_one(o, o.name == m.name))"
)]
pub struct ExtensionsSpec {
    /// Enable the server extensions runtime (`enabled` in `WADDLE_EXTENSIONS_JSON`).
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Absolute directory in which pulled Wasm components are cached (`cacheDir`). Defaults to
    /// `<persistence.mountPath>/extensions`; it must lie under `persistence.mountPath`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = 253))]
    #[x_kube(validation = "self.startsWith('/') && !self.contains('..') && size(self) > 1")]
    pub cache_dir: Option<String>,
    /// Extension modules loaded at server startup, in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = 32))]
    pub modules: Vec<ExtensionModuleSpec>,
}

/// Host capability an extension module may be granted. The runtime grants the intersection of
/// these and the capabilities the module's own manifest requests.
#[derive(
    JsonSchema, Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord,
)]
pub enum ExtensionCapabilityGrant {
    /// Emit a durable room-observation result for host-owned publication.
    #[serde(rename = "room.result.publish")]
    RoomResultPublish,
    /// Attach validated metadata and payloads to a message.
    #[serde(rename = "message.enrich")]
    MessageEnrich,
    /// Receive room-message observation hooks.
    #[serde(rename = "message.observe")]
    MessageObserve,
    /// Discover channels through the authorized host service.
    #[serde(rename = "host.channels.read")]
    HostChannelsRead,
    /// Discover community spaces through the authorized host service.
    #[serde(rename = "host.spaces.read")]
    HostSpacesRead,
    /// Read permitted room membership or occupancy information.
    #[serde(rename = "host.members.read")]
    HostMembersRead,
    /// Read visible account resource presence.
    #[serde(rename = "host.presence.read")]
    HostPresenceRead,
    /// Query authorized message archives.
    #[serde(rename = "host.mam.read")]
    HostMamRead,
    /// Read an authorized account roster.
    #[serde(rename = "host.roster.read")]
    HostRosterRead,
    /// Send messages through host-mediated XMPP services.
    #[serde(rename = "host.message.send")]
    HostMessageSend,
    /// Make bounded HTTP requests to `allowedHttpOrigins`.
    #[serde(rename = "outbound.http.request")]
    OutboundHttpRequest,
    /// Expose and handle XMPP ad-hoc commands.
    #[serde(rename = "commands")]
    Commands,
    /// Offer and invoke signed extension launch actions.
    #[serde(rename = "launch")]
    Launch,
    /// Publish payloads to declared PubSub nodes.
    #[serde(rename = "pubsub.publish")]
    PubSubPublish,
    /// Return immutable artifact references.
    #[serde(rename = "artifact.reference")]
    ArtifactReference,
    /// Expose declarative views and discoverable routes rendered by the host.
    #[serde(rename = "ui.declarative")]
    UiDeclarative,
}

impl ExtensionCapabilityGrant {
    /// Canonical wire token used in `WADDLE_EXTENSIONS_JSON`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RoomResultPublish => "room.result.publish",
            Self::MessageEnrich => "message.enrich",
            Self::MessageObserve => "message.observe",
            Self::HostChannelsRead => "host.channels.read",
            Self::HostSpacesRead => "host.spaces.read",
            Self::HostMembersRead => "host.members.read",
            Self::HostPresenceRead => "host.presence.read",
            Self::HostMamRead => "host.mam.read",
            Self::HostRosterRead => "host.roster.read",
            Self::HostMessageSend => "host.message.send",
            Self::OutboundHttpRequest => "outbound.http.request",
            Self::Commands => "commands",
            Self::Launch => "launch",
            Self::PubSubPublish => "pubsub.publish",
            Self::ArtifactReference => "artifact.reference",
            Self::UiDeclarative => "ui.declarative",
        }
    }
}

/// One digest-pinned extension module in `spec.extensions.modules`.
#[derive(KubeSchema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[x_kube(
    validation = "!has(self.roomObservation) || (has(self.capabilityGrants) && self.capabilityGrants.exists(g, g == 'message.observe'))",
    validation = "!has(self.allowedHttpOrigins) || size(self.allowedHttpOrigins) == 0 || (has(self.capabilityGrants) && self.capabilityGrants.exists(g, g == 'outbound.http.request'))",
    validation = "!has(self.capabilityGrants) || !self.capabilityGrants.exists(g, g == 'outbound.http.request') || (has(self.allowedHttpOrigins) && size(self.allowedHttpOrigins) > 0)"
)]
pub struct ExtensionModuleSpec {
    /// Plugin identifier: lowercase ASCII letters, digits and interior hyphens. Tenants enable
    /// the module by this name in `WaddleTenant.spec.extensions.enabledPlugins`.
    #[schemars(length(min = 1, max = 63))]
    #[x_kube(validation = r#"self.matches('^[a-z0-9]([a-z0-9-]*[a-z0-9])?$')"#)]
    pub name: String,
    /// OCI repository of the module artifact, without a tag or digest.
    #[schemars(length(min = 1, max = 253))]
    #[x_kube(
        validation = r#"!self.contains('@') && !self.matches(':[^/]+$') && !self.matches('\\s')"#
    )]
    pub registry: String,
    /// Immutable artifact digest, `sha256:` followed by 64 lowercase hex characters.
    #[x_kube(
        validation = r#"self.matches('^sha256:[a-f0-9]{64}$') && self != 'sha256:0000000000000000000000000000000000000000000000000000000000000000'"#
    )]
    pub digest: String,
    /// Payload namespace the module serves. Official XMPP namespaces are reserved. The operator
    /// also rejects two modules sharing one namespace (not CEL: `namespace` is a CEL keyword).
    #[schemars(length(min = 1, max = 253))]
    #[x_kube(
        validation = r#"!self.startsWith('urn:xmpp:') && !self.startsWith('jabber:') && !self.startsWith('http://jabber.org/')"#
    )]
    pub namespace: String,
    /// Guest configuration passed to module initialization. Secrets do not belong here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "free_form_object_schema")]
    pub config: Option<serde_json::Value>,
    /// Host capabilities granted to the module.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = 16))]
    #[x_kube(validation = "self.all(g, self.exists_one(o, o == g))")]
    pub capability_grants: Vec<ExtensionCapabilityGrant>,
    /// HTTPS origins (`https://host[:port]`) the module may reach with `outbound.http.request`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = 16), inner(length(max = 262)))]
    #[x_kube(validation = r#"self.all(o, o.matches('^https://[^/?#@]+$'))"#)]
    pub allowed_http_origins: Vec<String>,
    /// Bare room JIDs the module may target from provider webhook invocations without a user.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = 16), inner(length(max = 1023)))]
    #[x_kube(validation = r#"self.all(j, j.matches('^[^@/\\s]+@[^@/\\s]+$'))"#)]
    pub provider_room_grants: Vec<String>,
    /// Opt-in durable room observation. Omit to subscribe to no rooms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room_observation: Option<ExtensionRoomObservationSpec>,
    /// Per-invocation limits; omitted fields keep the server defaults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_limits: Option<ExtensionRuntimeLimitsSpec>,
}

/// Rooms an extension observes.
#[derive(JsonSchema, Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtensionObservationScopeKind {
    /// Only `scope.rooms`; an empty list revokes every room selection.
    #[serde(rename = "rooms")]
    Rooms,
    /// Every room the owning tenant hosts.
    #[serde(rename = "all-hosted-rooms")]
    AllHostedRooms,
}

/// Rooms selected for observation.
#[derive(KubeSchema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[x_kube(
    validation = "(self.kind == 'rooms') == has(self.rooms)",
    validation = "!has(self.rooms) || self.rooms.all(r, self.rooms.exists_one(o, o == r))"
)]
pub struct ExtensionObservationScopeSpec {
    /// Scope selector.
    pub kind: ExtensionObservationScopeKind,
    /// Bare room JIDs; required for `rooms`, forbidden for `all-hosted-rooms`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = 256), inner(length(max = 1023)))]
    pub rooms: Option<Vec<String>>,
}

/// Explicit opt-in to durable room observation for one extension module.
#[derive(KubeSchema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionRoomObservationSpec {
    /// Positive generation fencing stale observation configuration. Increase it whenever the
    /// artifact, configuration, grants, origins, scope or limits change.
    #[schemars(range(min = 1))]
    pub generation: u64,
    /// Rooms to observe.
    pub scope: ExtensionObservationScopeSpec,
    /// Per-replica concurrent invocation limit (server default `4`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 64))]
    pub max_concurrent: Option<u32>,
}

/// Execution and network bounds applied to each invocation of an extension module.
#[derive(KubeSchema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
#[x_kube(
    validation = "!has(self.httpTimeoutMs) || !has(self.invocationTimeoutMs) || self.httpTimeoutMs <= self.invocationTimeoutMs"
)]
pub struct ExtensionRuntimeLimitsSpec {
    /// Maximum time for one guest call, in milliseconds (server default `45000`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 120_000))]
    pub invocation_timeout_ms: Option<u32>,
    /// Wasm instruction-fuel budget per invocation (server default `50000000`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 1_000_000_000))]
    pub wasm_fuel: Option<u64>,
    /// Linear memory budget in bytes (server default 64 MiB).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1_048_576, max = 268_435_456))]
    pub memory_bytes: Option<u64>,
    /// Maximum time for each outbound HTTP request, in milliseconds (server default `30000`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 120_000))]
    pub http_timeout_ms: Option<u32>,
    /// Maximum outbound request body bytes (server default 256 KiB).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 1_048_576))]
    pub http_max_request_bytes: Option<u32>,
    /// Maximum accepted response body bytes (server default 1 MiB).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 4_194_304))]
    pub http_max_response_bytes: Option<u32>,
    /// Maximum outbound HTTP requests per invocation (server default `32`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 64))]
    pub http_max_requests: Option<u32>,
}

fn free_form_object_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({
        "type": "object",
        "x-kubernetes-preserve-unknown-fields": true
    })
}

/// Source mode for PostgreSQL connectivity.
#[derive(JsonSchema, Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PostgresSourceMode {
    /// Observe an external CloudNativePG `Cluster` (`postgresql.cnpg.io/v1`).
    #[default]
    CloudNativePg,
    /// Use a pre-existing PostgreSQL connection `Secret` and optional `Service`.
    External,
}

/// PostgreSQL dependency configuration (`WaddleServer` observes, never creates, Postgres).
#[derive(KubeSchema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[x_kube(
    cel,
    validation = "(self.mode == 'CloudNativePg' && has(self.cnpg) && !has(self.external)) || (self.mode == 'External' && has(self.external) && !has(self.cnpg))"
)]
pub struct PostgresDependencySpec {
    /// Selects how the PostgreSQL endpoint and credentials are discovered.
    #[serde(default)]
    pub mode: PostgresSourceMode,

    /// CloudNativePG cluster source when `mode` is `CloudNativePg`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cnpg: Option<CloudNativePgSource>,

    /// External PostgreSQL secret source when `mode` is `External`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external: Option<ExternalPostgresSource>,

    /// Restricted PostgreSQL runtime configuration matching `waddle-server` helm chart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restricted_runtime: Option<RestrictedRuntimeSpec>,
}

/// Reference to a CloudNativePG `Cluster` in the same namespace.
#[derive(KubeSchema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CloudNativePgSource {
    /// Name of the `postgresql.cnpg.io/v1` `Cluster` resource in this namespace.
    #[x_kube(validation = "size(self) > 0")]
    pub cluster_name: String,

    /// Optional override for the application credential `Secret`. When omitted,
    /// the operator reads `Cluster.spec.bootstrap.initdb.secret.name` or defaults
    /// to `<clusterName>-app`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_name: Option<String>,

    /// Key in the CNPG application secret holding the connection URI (`uri` by default).
    #[serde(default = "default_uri_key")]
    pub uri_key: String,

    /// Key holding the username when the secret uses `kubernetes.io/basic-auth` format.
    #[serde(default = "default_username_key")]
    pub username_key: String,

    /// Key holding the password when the secret uses `kubernetes.io/basic-auth` format.
    #[serde(default = "default_password_key")]
    pub password_key: String,

    /// Require CNPG `Ready=True`, `readyInstances >= 1`, and a non-empty `currentPrimary`
    /// before moving out of `Pending`.
    #[serde(default = "default_true")]
    pub require_healthy: bool,
}

/// Reference to an external PostgreSQL connection secret in the same namespace.
#[derive(KubeSchema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ExternalPostgresSource {
    /// Name of the same-namespace `Secret` containing the Postgres DSN.
    #[x_kube(validation = "size(self) > 0")]
    pub secret_name: String,

    /// Key inside `secretName` holding the connection URI.
    #[serde(default = "default_uri_key")]
    pub uri_key: String,

    /// Optional same-namespace Kubernetes `Service` whose ready endpoints are checked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_name: Option<String>,
}

/// Restricted PostgreSQL runtime configuration (verified TLS + non-owner login + handoff).
#[derive(KubeSchema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RestrictedRuntimeSpec {
    /// Enables restricted runtime wiring (`WADDLE_DB_RUNTIME_ATTESTATION`, CA mount, role env).
    #[serde(default)]
    pub enabled: bool,

    /// 40-character lower-case Git SHA matching the server release image (`WADDLE_GIT_SHA`).
    #[serde(default)]
    pub release_git_sha: String,

    /// PostgreSQL application schema name (`WADDLE_XMPP_MAM_CLAIM_SCHEMA`).
    #[serde(default = "default_schema_public")]
    pub schema: String,

    /// PostgreSQL primary read-write service host.
    #[serde(default)]
    pub database_host: String,

    /// PostgreSQL port.
    #[serde(default = "default_pg_port")]
    pub database_port: u16,

    /// PostgreSQL database name.
    #[serde(default)]
    pub database_name: String,

    /// Same-namespace Secret containing the PostgreSQL server CA certificate.
    #[serde(default)]
    pub ca_secret_name: String,

    /// Key inside `caSecretName` containing the PEM CA certificate.
    #[serde(default = "default_ca_key")]
    pub ca_secret_key: String,

    /// Same-namespace Secret containing the restricted runtime login password.
    #[serde(default)]
    pub runtime_credential_secret: String,

    /// Key inside `runtimeCredentialSecret` holding the URL-safe password.
    #[serde(default = "default_password_key")]
    pub runtime_credential_key: String,

    /// Same-namespace ConfigMap holding the `handoff.json` attestation document.
    #[serde(default)]
    pub handoff_config_map_name: String,

    /// Role names shared with the server binary.
    pub roles: RestrictedRuntimeRolesSpec,
}

/// Role names required by the restricted PostgreSQL runtime.
#[derive(JsonSchema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct RestrictedRuntimeRolesSpec {
    /// Login that ran the owner phase (`WADDLE_DB_MIGRATOR_LOGIN`).
    pub migrator_login: String,
    /// Schema owner role (`WADDLE_XMPP_MAM_SCHEMA_OWNER`).
    pub schema_owner: String,
    /// Least-privilege runtime serving login.
    pub runtime_login: String,
    /// Attestor installer login.
    pub attestor_installer_login: String,
    /// Attestor definer role.
    pub attestor_definer_role: String,
    /// Attestor schema name.
    pub attestor_schema: String,
}

/// Source mode for SpiceDB connectivity.
#[derive(JsonSchema, Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SpiceDbSourceMode {
    /// Observe an external `SpiceDBCluster` (`authzed.com/v1alpha1`).
    #[default]
    SpiceDbOperator,
    /// Connect to a pre-existing SpiceDB endpoint and optional `Service`.
    External,
}

/// SpiceDB dependency configuration (`WaddleServer` observes, never creates, SpiceDB).
#[derive(KubeSchema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[x_kube(
    cel,
    validation = "(self.mode == 'SpiceDbOperator' && has(self.operator) && !has(self.external)) || (self.mode == 'External' && has(self.external) && !has(self.operator))"
)]
pub struct SpiceDbDependencySpec {
    /// Selects how the SpiceDB endpoint and readiness are discovered.
    #[serde(default)]
    pub mode: SpiceDbSourceMode,

    /// `SpiceDBCluster` reference when `mode` is `SpiceDbOperator`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operator: Option<SpiceDbOperatorSource>,

    /// Explicit endpoint configuration when `mode` is `External`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external: Option<ExternalSpiceDbSource>,
}

/// Reference to an AuthZed `SpiceDBCluster` in the same namespace.
#[derive(KubeSchema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SpiceDbOperatorSource {
    /// Name of the `authzed.com/v1alpha1` `SpiceDBCluster` resource in this namespace.
    #[x_kube(validation = "size(self) > 0")]
    pub cluster_name: String,

    /// Optional Service name override (defaults to `clusterName`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_name: Option<String>,

    /// gRPC port exposed by the SpiceDB Service (default `50051`).
    #[serde(default = "default_spicedb_port")]
    pub port: u16,

    /// Override `WADDLE_SPICEDB_INSECURE`. When unset, derived automatically from
    /// `SpiceDBCluster.spec.config.tlsSecretName` (`true` when absent, `false` when set).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub insecure: Option<bool>,

    /// Optional explicit Secret key override for `WADDLE_SPICEDB_PRESHARED_KEY`.
    /// In ESO mode, defaults to the ESO target secret (`WADDLE_SPICEDB_PRESHARED_KEY`).
    /// In YOLO mode, defaults to `SpiceDBCluster.spec.secretName` (`preshared_key`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preshared_key_secret_ref: Option<SecretKeyRef>,

    /// Require `SpiceDBCluster` healthy status and >= 1 ready endpoint before leaving `Pending`.
    #[serde(default = "default_true")]
    pub require_ready: bool,
}

/// External SpiceDB endpoint specification in the same namespace.
#[derive(KubeSchema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ExternalSpiceDbSource {
    /// Full gRPC URI for SpiceDB (e.g. `http://spicedb:50051` or `https://spicedb.internal:50051`).
    #[x_kube(validation = "size(self) > 0")]
    pub endpoint: String,

    /// Controls `WADDLE_SPICEDB_INSECURE`.
    #[serde(default)]
    pub insecure: bool,

    /// Optional same-namespace Kubernetes `Service` whose ready endpoints are verified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_name: Option<String>,

    /// Optional explicit Secret key reference for `WADDLE_SPICEDB_PRESHARED_KEY`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preshared_key_secret_ref: Option<SecretKeyRef>,
}

fn default_turso_data_dir() -> String {
    "/var/lib/waddle/tenants".to_owned()
}

const fn default_openfga_port() -> u16 {
    8080
}

fn default_http_scheme() -> String {
    "http".to_owned()
}

fn default_scaleway_base_url() -> String {
    "https://api.scaleway.com".to_owned()
}

fn default_scaleway_region() -> String {
    "fr-par".to_owned()
}

fn default_vault_mount() -> String {
    "transit".to_owned()
}

fn default_broker_data_dir() -> String {
    "/var/lib/waddle/broker".to_owned()
}

fn default_uri_key() -> String {
    "uri".to_owned()
}

fn default_username_key() -> String {
    "username".to_owned()
}

fn default_password_key() -> String {
    "password".to_owned()
}

fn default_schema_public() -> String {
    "public".to_owned()
}

const fn default_pg_port() -> u16 {
    5432
}

fn default_ca_key() -> String {
    "ca.crt".to_owned()
}

const fn default_spicedb_port() -> u16 {
    50051
}

const fn default_true() -> bool {
    true
}
