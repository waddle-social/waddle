use std::collections::BTreeSet;
use std::fmt;

use url::Url;

use crate::dependencies::{
    AuthzBackendKind, AuthzSpec, BrokerKmsProviderKind, BrokerSpec, ExtensionCapabilityGrant,
    ExtensionModuleSpec, ExtensionObservationScopeKind, ExtensionsSpec, OpenFgaDependencySpec,
    PostgresDependencySpec, PostgresSourceMode, RestrictedRuntimeSpec, StorageBackendKind,
    StorageSpec,
};
use crate::identifiers::{
    DeploymentUuid, GitSha, ImageDigest, PgIdentifier, ResourceName, XmppDomain,
};
use crate::secrets::{SecretProviderMode, SecretsSpec};
use crate::server_config::{
    PersistenceAccessMode, UpdateStrategyKind, SHUTDOWN_KILL_MARGIN_SECS,
    SHUTDOWN_RETIRE_BUDGET_SECS, SHUTDOWN_TERMINAL_SWEEP_BUDGET_SECS,
};
use crate::waddle_server::{ServerCallsSpec, WaddleServerSpec};

const WS_KEEPALIVE_MAX_INTERVAL_SECS: u64 = 120;
const WS_KEEPALIVE_MAX_MISS_LIMIT: u64 = 10;
const MAX_INGRESS_KNOB: u32 = 32;

const RESERVED_OPERATOR_ENV_KEYS: &[&str] = &[
    "WADDLE_SESSION_KEY",
    "WADDLE_OCCUPANT_ID_SECRET",
    "WADDLE_DATABASE_URL",
    "WADDLE_OPENFGA_API_TOKEN",
    "WADDLE_SCW_KMS_AUTH_TOKEN",
    "WADDLE_VAULT_TOKEN",
    "WADDLE_EXTENSIONS_JSON",
    "WADDLE_CLUSTERING_KEYPAIR_POOL",
    "WADDLE_DB_RUNTIME_ATTESTATION",
    "WADDLE_RUNTIME_DB_PASSWORD",
    "WADDLE_DB_MIGRATOR_LOGIN",
    "WADDLE_XMPP_MAM_SCHEMA_OWNER",
    "WADDLE_XMPP_MAM_CLAIM_SCHEMA",
    "WADDLE_CALLS_MAX_RECORDING_RETENTION_DAYS",
    "WADDLE_AUDIT_RETENTION_MIN_DAYS",
    "WADDLE_CALLS_MAX_GUEST_INVITATION_LIFETIME_SECONDS",
];

const DEFAULT_RECORDING_RETENTION_ENV: &str = "WADDLE_CALLS_DEFAULT_RECORDING_RETENTION_DAYS";
const DEFAULT_AUDIT_RETENTION_ENV: &str = "WADDLE_AUDIT_RETENTION_DEFAULT_DAYS";

/// Individual rule failure returned by [`validate_spec`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ValidationViolation {
    /// Replica count cannot be negative.
    NegativeReplicas {
        /// Supplied replica count.
        replicas: i32,
    },
    /// Multi-replica deployments require clustering enabled.
    MultiReplicaRequiresClustering {
        /// Supplied replica count.
        replicas: i32,
    },
    /// Turso single-writer storage requires `replicas <= 1`, `clustering.enabled=false`, and `Recreate`.
    TursoSingleWriterViolation,
    /// YOLO secret generation is restricted to single-replica non-clustered deployments.
    YoloForbidsClusteringOrMultiReplica,
    /// `terminationGracePeriodSeconds` is below the required ordered-shutdown floor.
    TerminationGraceBelowFloor {
        /// Configured grace period.
        configured: i64,
        /// Minimum safe floor in seconds.
        minimum_floor: i64,
    },
    /// Negative shutdown or claim-release timer.
    NegativeShutdownDuration {
        /// Field name.
        field: &'static str,
    },
    /// `RollingUpdate` with an RWO PVC can deadlock on Multi-Attach.
    RollingUpdateWithRwoPvc,
    /// `replicas > 1` with an RWO PVC can deadlock scheduling/attachment.
    MultiReplicaWithRwoPvc,
    /// Clustering requires a valid `deployment.uuid`.
    ClusteringRequiresDeploymentUuid,
    /// Clustering requires S3 or `ReadWriteMany` persistence.
    ClusteringRequiresSharedStorage,
    /// Clustering requires at least one listen multiaddr.
    ClusteringRequiresListenAddrs,
    /// Enrolled clustering keypool count is below `replicas + maxSurge + headroom`.
    InsufficientClusteringKeypool {
        /// Configured `enrolledKeyCount`.
        enrolled: i32,
        /// Minimum required key count.
        required: i32,
    },
    /// Non-YOLO Postgres deployments require `deployment.uuid` for DB lineage attestation.
    DeploymentUuidRequiredInEsoMode,
    /// Invalid `deployment.uuid` format.
    InvalidDeploymentUuid,
    /// Invalid `deployment.lineageAction` syntax.
    InvalidLineageAction,
    /// `deployment.lineageAction` requires `deployment.uuid`.
    LineageActionRequiresDeploymentUuid,
    /// `deployment.lineageAction` is prohibited with `restrictedRuntime`.
    LineageActionForbiddenInRestrictedRuntime,
    /// Invalid `restrictedRuntime` setting.
    InvalidRestrictedRuntime {
        /// Description of the invalid field.
        detail: String,
    },
    /// Invalid `image.digest` or zero digest.
    InvalidImageDigest,
    /// `baseUrl` must be an `http://` or `https://` URL with host.
    InvalidBaseUrl,
    /// `xmpp.domain` failed canonical domain validation.
    InvalidXmppDomain,
    /// `xmpp.publicWebsocketUrl` must be `ws://` or `wss://` without userinfo/query/fragment.
    InvalidPublicWebsocketUrl,
    /// Invalid Kubernetes resource name reference.
    InvalidResourceName {
        /// Field path.
        field: &'static str,
    },
    /// Discriminated dependency, broker, or secrets struct is inconsistent with its mode/backend.
    InconsistentDiscriminatedSpec {
        /// Section name.
        section: &'static str,
        /// Explanation.
        detail: &'static str,
    },
    /// `s3` endpoint and bucket must both be non-empty.
    IncompleteS3Config,
    /// `s2s.enabled` requires `s2s.configMapName`.
    S2sRequiresConfigMap,
    /// Numeric configuration field is outside the range accepted by `waddle-server`.
    OutOfRange {
        /// Field name.
        field: &'static str,
        /// Minimum inclusive bound.
        min: u64,
        /// Maximum inclusive bound.
        max: u64,
        /// Supplied value.
        actual: u64,
    },
    /// Invalid `spec.extensions` setting.
    InvalidExtensions {
        /// Description of the invalid field.
        detail: String,
    },
    /// A call retention default is not a positive whole number.
    InvalidCallRetentionDefault {
        /// Environment variable name.
        key: &'static str,
    },
    /// The maximum recording retention is below the effective default.
    RecordingRetentionMaximumBelowDefault {
        /// Configured maximum.
        maximum: u32,
        /// Effective default.
        default: u32,
    },
    /// The minimum audit retention is above the effective default.
    AuditRetentionMinimumAboveDefault {
        /// Configured minimum.
        minimum: u32,
        /// Effective default.
        default: u32,
    },
    /// `extraEnv` attempted to overwrite an operator-managed key.
    ReservedExtraEnvKey {
        /// Colliding key name.
        key: String,
    },
}

impl fmt::Display for ValidationViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NegativeReplicas { replicas } => {
                write!(f, "spec.replicas ({replicas}) must be >= 0")
            }
            Self::MultiReplicaRequiresClustering { replicas } => write!(
                f,
                "spec.replicas ({replicas}) > 1 requires spec.clustering.enabled=true"
            ),
            Self::TursoSingleWriterViolation => write!(
                f,
                "spec.storage.backend=Turso enforces single-writer safety (replicas <= 1, clustering.enabled=false, updateStrategy=Recreate)"
            ),
            Self::YoloForbidsClusteringOrMultiReplica => write!(
                f,
                "Yolo secret mode only supports single-replica non-clustered deployments (replicas <= 1 and clustering.enabled=false)"
            ),
            Self::TerminationGraceBelowFloor {
                configured,
                minimum_floor,
            } => write!(
                f,
                "spec.shutdown.terminationGracePeriodSeconds ({configured}) must be >= {minimum_floor}"
            ),
            Self::NegativeShutdownDuration { field } => {
                write!(f, "{field} must be >= 0")
            }
            Self::RollingUpdateWithRwoPvc => write!(
                f,
                "spec.updateStrategy=RollingUpdate with a ReadWriteOnce PVC can deadlock on Multi-Attach; use Recreate, ReadWriteMany, or persistence.allowUnsafeRwoScale=true"
            ),
            Self::MultiReplicaWithRwoPvc => write!(
                f,
                "spec.replicas > 1 with a ReadWriteOnce PVC is unschedulable; use ReadWriteMany, disable persistence, or set persistence.allowUnsafeRwoScale=true"
            ),
            Self::ClusteringRequiresDeploymentUuid => {
                write!(f, "spec.clustering.enabled=true requires spec.deployment.uuid")
            }
            Self::ClusteringRequiresSharedStorage => write!(
                f,
                "spec.clustering.enabled=true requires spec.s3 or persistence.accessModes containing ReadWriteMany"
            ),
            Self::ClusteringRequiresListenAddrs => {
                write!(f, "spec.clustering.enabled=true requires at least one listenAddrs entry")
            }
            Self::InsufficientClusteringKeypool { enrolled, required } => write!(
                f,
                "spec.clustering.enrolledKeyCount ({enrolled}) must be >= {required} (replicas + maxSurge + keypairHeadroom)"
            ),
            Self::DeploymentUuidRequiredInEsoMode => {
                write!(f, "spec.deployment.uuid is required in ExternalSecrets Postgres mode")
            }
            Self::InvalidDeploymentUuid => {
                write!(f, "spec.deployment.uuid must be a lower-case RFC-4122 UUID")
            }
            Self::InvalidLineageAction => write!(
                f,
                "spec.deployment.lineageAction must be 'enroll' or 'adopt=<uuid>[,<uuid>...]'"
            ),
            Self::LineageActionRequiresDeploymentUuid => write!(
                f,
                "spec.deployment.lineageAction requires spec.deployment.uuid"
            ),
            Self::LineageActionForbiddenInRestrictedRuntime => write!(
                f,
                "spec.deployment.lineageAction cannot be set when restrictedRuntime.enabled=true"
            ),
            Self::InvalidRestrictedRuntime { detail } => {
                write!(f, "spec.storage.postgres.restrictedRuntime invalid: {detail}")
            }
            Self::InvalidImageDigest => {
                write!(f, "spec.image.digest must match sha256:<64 lower-case hex> and not be zero")
            }
            Self::InvalidBaseUrl => {
                write!(f, "spec.baseUrl must be a valid http:// or https:// URL with a host")
            }
            Self::InvalidXmppDomain => {
                write!(f, "spec.xmpp.domain must be a valid canonical lower-case DNS domain")
            }
            Self::InvalidPublicWebsocketUrl => write!(
                f,
                "spec.xmpp.publicWebsocketUrl must use ws:// or wss:// with host and without userinfo/query/fragment"
            ),
            Self::InvalidResourceName { field } => {
                write!(f, "{field} must be a valid lower-case Kubernetes resource name")
            }
            Self::InconsistentDiscriminatedSpec { section, detail } => {
                write!(f, "{section}: {detail}")
            }
            Self::IncompleteS3Config => {
                write!(f, "spec.s3.endpoint and spec.s3.bucket must both be non-empty")
            }
            Self::S2sRequiresConfigMap => {
                write!(f, "spec.s2s.enabled=true requires spec.s2s.configMapName")
            }
            Self::OutOfRange {
                field,
                min,
                max,
                actual,
            } => write!(f, "{field} ({actual}) must be between {min} and {max}"),
            Self::InvalidExtensions { detail } => write!(f, "spec.extensions: {detail}"),
            Self::InvalidCallRetentionDefault { key } => write!(
                f,
                "spec.extraEnv.{key} must be a whole number of at least 1"
            ),
            Self::RecordingRetentionMaximumBelowDefault { maximum, default } => write!(
                f,
                "spec.calls.maxRecordingRetentionDays ({maximum}) must not be below the default recording retention ({default})"
            ),
            Self::AuditRetentionMinimumAboveDefault { minimum, default } => write!(
                f,
                "the default audit retention ({default}) must not be below the minimum audit retention ({minimum}, spec.calls.minAuditRetentionDays or 30)"
            ),
            Self::ReservedExtraEnvKey { key } => write!(
                f,
                "spec.extraEnv cannot override operator-managed variable {key}"
            ),
        }
    }
}

/// Aggregated validation errors for a `WaddleServerSpec`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid WaddleServer specification ({} violation(s))", .violations.len())]
pub struct ValidationReport {
    violations: Vec<ValidationViolation>,
}

impl ValidationReport {
    /// Returns the ordered list of spec validation violations.
    #[must_use]
    pub fn violations(&self) -> &[ValidationViolation] {
        &self.violations
    }

    /// Renders concise, semicolon-delimited diagnostic messages safe for CRD status/events.
    #[must_use]
    pub fn summary(&self) -> String {
        self.violations
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("; ")
    }
}

/// Normalized values derived from a validated [`WaddleServerSpec`].
#[must_use]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedSpec {
    /// Effective desired replica count (`1` when omitted for HPA).
    pub effective_replicas: i32,
    /// Enforced pod `terminationGracePeriodSeconds`.
    pub termination_grace_period_seconds: i64,
    /// Parsed deployment UUID if supplied in spec.
    pub deployment_uuid: Option<DeploymentUuid>,
    /// Canonical XMPP domain.
    pub xmpp_domain: XmppDomain,
}

/// Validates a [`WaddleServerSpec`] against all server startup and Kubernetes invariants.
///
/// # Errors
/// Returns a [`ValidationReport`] containing every detected violation when invalid.
pub fn validate_spec(spec: &WaddleServerSpec) -> Result<ValidatedSpec, ValidationReport> {
    let mut violations = Vec::new();
    let effective_replicas = spec.effective_replicas();

    validate_replicas_and_clustering(spec, effective_replicas, &mut violations);
    let termination_grace_period_seconds = validate_shutdown_floor(spec, &mut violations);
    validate_persistence_and_strategy(spec, effective_replicas, &mut violations);
    let deployment_uuid = validate_deployment_identity(spec, &mut violations);
    validate_image_and_urls(spec, &mut violations);
    let xmpp_domain = validate_xmpp(spec, &mut violations);
    validate_storage(&spec.storage, &mut violations);
    validate_authz(&spec.authz, &mut violations);
    if let Some(broker) = &spec.broker {
        validate_broker(broker, &mut violations);
    }
    if let Some(extensions) = &spec.extensions {
        validate_extensions(extensions, &spec.persistence.mount_path, &mut violations);
    }
    validate_secrets(&spec.secrets, &mut violations);
    validate_numeric_knobs(spec, &mut violations);
    validate_ingress_routing(&spec.ingress, &mut violations);
    validate_calls(spec, &mut violations);
    validate_s3_and_s2s_and_env(spec, &mut violations);

    if !violations.is_empty() {
        return Err(ValidationReport { violations });
    }

    Ok(ValidatedSpec {
        effective_replicas,
        termination_grace_period_seconds,
        deployment_uuid,
        xmpp_domain: xmpp_domain.unwrap_or_else(|| {
            // Unreachable when violations is empty; domain was validated above.
            XmppDomain::try_new("localhost").unwrap_or_else(|_| unreachable!())
        }),
    })
}

fn validate_replicas_and_clustering(
    spec: &WaddleServerSpec,
    effective_replicas: i32,
    violations: &mut Vec<ValidationViolation>,
) {
    if let Some(replicas) = spec.replicas {
        if replicas < 0 {
            violations.push(ValidationViolation::NegativeReplicas { replicas });
        }
    }

    if spec.storage.backend == StorageBackendKind::Turso
        && (effective_replicas > 1
            || spec.clustering.enabled
            || spec.update_strategy != UpdateStrategyKind::Recreate)
    {
        violations.push(ValidationViolation::TursoSingleWriterViolation);
    }

    if effective_replicas > 1 && !spec.clustering.enabled {
        violations.push(ValidationViolation::MultiReplicaRequiresClustering {
            replicas: effective_replicas,
        });
    }

    if spec.secrets.mode == SecretProviderMode::Yolo
        && (effective_replicas > 1 || spec.clustering.enabled)
    {
        violations.push(ValidationViolation::YoloForbidsClusteringOrMultiReplica);
    }

    if spec.clustering.enabled {
        if spec
            .deployment
            .uuid
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .is_none()
        {
            violations.push(ValidationViolation::ClusteringRequiresDeploymentUuid);
        }

        let has_s3 = spec
            .s3
            .as_ref()
            .is_some_and(|s3| !s3.endpoint.trim().is_empty() && !s3.bucket.trim().is_empty());
        let has_rwx = spec
            .persistence
            .access_modes
            .contains(&PersistenceAccessMode::ReadWriteMany);
        if !has_s3 && !has_rwx {
            violations.push(ValidationViolation::ClusteringRequiresSharedStorage);
        }

        if spec.clustering.listen_addrs.is_empty() {
            violations.push(ValidationViolation::ClusteringRequiresListenAddrs);
        }

        if spec.secrets.mode == SecretProviderMode::ExternalSecrets {
            let max_surge = match spec.update_strategy {
                UpdateStrategyKind::RollingUpdate => 1,
                UpdateStrategyKind::Recreate => 0,
            };
            let required = effective_replicas
                .saturating_add(max_surge)
                .saturating_add(spec.clustering.keypair_headroom);
            if spec.clustering.enrolled_key_count < required {
                violations.push(ValidationViolation::InsufficientClusteringKeypool {
                    enrolled: spec.clustering.enrolled_key_count,
                    required,
                });
            }
        }
    }
}

fn validate_shutdown_floor(
    spec: &WaddleServerSpec,
    violations: &mut Vec<ValidationViolation>,
) -> i64 {
    if spec.shutdown.pre_stop_sleep_seconds < 0 {
        violations.push(ValidationViolation::NegativeShutdownDuration {
            field: "spec.shutdown.preStopSleepSeconds",
        });
    }
    if spec.shutdown.drain_timeout_seconds < 0 {
        violations.push(ValidationViolation::NegativeShutdownDuration {
            field: "spec.shutdown.drainTimeoutSeconds",
        });
    }
    if spec.clustering.claim_release_budget_seconds < 0 {
        violations.push(ValidationViolation::NegativeShutdownDuration {
            field: "spec.clustering.claimReleaseBudgetSeconds",
        });
    }

    let floor = spec
        .shutdown
        .pre_stop_sleep_seconds
        .max(0)
        .saturating_add(spec.shutdown.drain_timeout_seconds.max(0))
        .saturating_add(spec.clustering.claim_release_budget_seconds.max(0))
        .saturating_add(SHUTDOWN_RETIRE_BUDGET_SECS)
        .saturating_add(SHUTDOWN_TERMINAL_SWEEP_BUDGET_SECS)
        .saturating_add(SHUTDOWN_KILL_MARGIN_SECS);

    match spec.shutdown.termination_grace_period_seconds {
        Some(configured) if configured < floor => {
            violations.push(ValidationViolation::TerminationGraceBelowFloor {
                configured,
                minimum_floor: floor,
            });
            floor
        }
        Some(configured) => configured,
        None => floor,
    }
}

fn validate_persistence_and_strategy(
    spec: &WaddleServerSpec,
    effective_replicas: i32,
    violations: &mut Vec<ValidationViolation>,
) {
    let has_rwo = spec
        .persistence
        .access_modes
        .contains(&PersistenceAccessMode::ReadWriteOnce);
    if spec.persistence.enabled && has_rwo && !spec.persistence.allow_unsafe_rwo_scale {
        if spec.update_strategy == UpdateStrategyKind::RollingUpdate {
            violations.push(ValidationViolation::RollingUpdateWithRwoPvc);
        }
        if effective_replicas > 1 {
            violations.push(ValidationViolation::MultiReplicaWithRwoPvc);
        }
    }
    if let Some(claim) = spec.persistence.existing_claim.as_deref() {
        validate_resource_name(claim, "spec.persistence.existingClaim", violations);
    }
}

fn validate_deployment_identity(
    spec: &WaddleServerSpec,
    violations: &mut Vec<ValidationViolation>,
) -> Option<DeploymentUuid> {
    let parsed_uuid = match spec.deployment.uuid.as_deref() {
        Some(raw) if !raw.trim().is_empty() => match DeploymentUuid::parse_exact(raw) {
            Ok(uuid) => Some(uuid),
            Err(_) => {
                violations.push(ValidationViolation::InvalidDeploymentUuid);
                None
            }
        },
        _ => {
            if spec.secrets.mode == SecretProviderMode::ExternalSecrets
                && spec.storage.backend == StorageBackendKind::Postgres
            {
                violations.push(ValidationViolation::DeploymentUuidRequiredInEsoMode);
            }
            None
        }
    };

    if let Some(raw_action) = spec.deployment.lineage_action.as_deref() {
        let trimmed = raw_action.trim();
        if trimmed.is_empty() {
            violations.push(ValidationViolation::InvalidLineageAction);
        } else {
            if parsed_uuid.is_none() {
                violations.push(ValidationViolation::LineageActionRequiresDeploymentUuid);
            }
            let restricted = spec
                .storage
                .postgres
                .as_ref()
                .and_then(|pg| pg.restricted_runtime.as_ref())
                .is_some_and(|r| r.enabled);
            if restricted {
                violations.push(ValidationViolation::LineageActionForbiddenInRestrictedRuntime);
            }
            if trimmed != "enroll" {
                let valid_adopt = trimmed.strip_prefix("adopt=").is_some_and(|list| {
                    !list.is_empty()
                        && list
                            .split(',')
                            .all(|entry| DeploymentUuid::parse_exact(entry.trim()).is_ok())
                });
                if !valid_adopt {
                    violations.push(ValidationViolation::InvalidLineageAction);
                }
            }
        }
    }

    parsed_uuid
}

fn validate_image_and_urls(spec: &WaddleServerSpec, violations: &mut Vec<ValidationViolation>) {
    if let Some(digest) = spec.image.digest.as_deref() {
        if ImageDigest::try_new(digest).is_err() {
            violations.push(ValidationViolation::InvalidImageDigest);
        }
    }
    let valid = Url::parse(spec.base_url.trim())
        .is_ok_and(|url| matches!(url.scheme(), "http" | "https") && url.host().is_some());
    if !valid {
        violations.push(ValidationViolation::InvalidBaseUrl);
    }
}

fn validate_xmpp(
    spec: &WaddleServerSpec,
    violations: &mut Vec<ValidationViolation>,
) -> Option<XmppDomain> {
    let domain = match XmppDomain::try_new(spec.xmpp.domain.trim()) {
        Ok(domain) => Some(domain),
        Err(_) => {
            violations.push(ValidationViolation::InvalidXmppDomain);
            None
        }
    };

    if let Some(ws_raw) = spec.xmpp.public_websocket_url.as_deref() {
        let valid = Url::parse(ws_raw.trim()).is_ok_and(|url| {
            matches!(url.scheme(), "ws" | "wss")
                && url.host().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
        });
        if !valid {
            violations.push(ValidationViolation::InvalidPublicWebsocketUrl);
        }
    }

    if let Some(tls_secret) = spec.xmpp.tls_secret_name.as_deref() {
        validate_resource_name(tls_secret, "spec.xmpp.tlsSecretName", violations);
    }

    domain
}

fn validate_storage(storage: &StorageSpec, violations: &mut Vec<ValidationViolation>) {
    match (storage.backend, &storage.turso, &storage.postgres) {
        (StorageBackendKind::Turso, maybe_turso, None) => {
            if let Some(turso) = maybe_turso {
                if turso.data_dir.trim().is_empty() {
                    violations.push(ValidationViolation::InconsistentDiscriminatedSpec {
                        section: "spec.storage.turso.dataDir",
                        detail: "dataDir must not be empty",
                    });
                }
            }
        }
        (StorageBackendKind::Postgres, None, Some(pg)) => {
            validate_postgres(pg, violations);
        }
        _ => violations.push(ValidationViolation::InconsistentDiscriminatedSpec {
            section: "spec.storage",
            detail: "backend must match the populated turso or postgres block exclusively",
        }),
    }
}

fn validate_postgres(postgres: &PostgresDependencySpec, violations: &mut Vec<ValidationViolation>) {
    match (postgres.mode, &postgres.cnpg, &postgres.external) {
        (PostgresSourceMode::CloudNativePg, Some(cnpg), None) => {
            validate_resource_name(
                &cnpg.cluster_name,
                "spec.storage.postgres.cnpg.clusterName",
                violations,
            );
            if let Some(secret) = cnpg.secret_name.as_deref() {
                validate_resource_name(secret, "spec.storage.postgres.cnpg.secretName", violations);
            }
        }
        (PostgresSourceMode::External, None, Some(ext)) => {
            validate_resource_name(
                &ext.secret_name,
                "spec.storage.postgres.external.secretName",
                violations,
            );
            if let Some(svc) = ext.service_name.as_deref() {
                validate_resource_name(
                    svc,
                    "spec.storage.postgres.external.serviceName",
                    violations,
                );
            }
        }
        _ => violations.push(ValidationViolation::InconsistentDiscriminatedSpec {
            section: "spec.storage.postgres",
            detail: "mode must match the populated cnpg or external block exclusively",
        }),
    }

    if let Some(restricted) = &postgres.restricted_runtime {
        if restricted.enabled {
            validate_restricted_runtime(restricted, violations);
        }
    }
}

fn validate_restricted_runtime(
    restricted: &RestrictedRuntimeSpec,
    violations: &mut Vec<ValidationViolation>,
) {
    if GitSha::try_new(&restricted.release_git_sha).is_err() {
        violations.push(ValidationViolation::InvalidRestrictedRuntime {
            detail: "releaseGitSha must be a 40-character lower-case hexadecimal SHA".to_owned(),
        });
    }
    let pg_checks = [
        ("schema", &restricted.schema),
        ("databaseName", &restricted.database_name),
        ("roles.migratorLogin", &restricted.roles.migrator_login),
        ("roles.schemaOwner", &restricted.roles.schema_owner),
        ("roles.runtimeLogin", &restricted.roles.runtime_login),
        (
            "roles.attestorInstallerLogin",
            &restricted.roles.attestor_installer_login,
        ),
        (
            "roles.attestorDefinerRole",
            &restricted.roles.attestor_definer_role,
        ),
        ("roles.attestorSchema", &restricted.roles.attestor_schema),
    ];
    for (field, value) in pg_checks {
        if PgIdentifier::try_new(value).is_err() {
            violations.push(ValidationViolation::InvalidRestrictedRuntime {
                detail: format!("{field} must be a lower-case PostgreSQL identifier"),
            });
        }
    }
    if restricted.database_host.trim().is_empty() {
        violations.push(ValidationViolation::InvalidRestrictedRuntime {
            detail: "databaseHost must not be empty".to_owned(),
        });
    }
    validate_resource_name(
        &restricted.ca_secret_name,
        "spec.storage.postgres.restrictedRuntime.caSecretName",
        violations,
    );
    validate_resource_name(
        &restricted.runtime_credential_secret,
        "spec.storage.postgres.restrictedRuntime.runtimeCredentialSecret",
        violations,
    );
    validate_resource_name(
        &restricted.handoff_config_map_name,
        "spec.storage.postgres.restrictedRuntime.handoffConfigMapName",
        violations,
    );
}

fn validate_authz(authz: &AuthzSpec, violations: &mut Vec<ValidationViolation>) {
    match (authz.backend, &authz.openfga) {
        (AuthzBackendKind::OpenFga, Some(openfga)) => validate_openfga(openfga, violations),
        (AuthzBackendKind::OpenFga, None) => {
            violations.push(ValidationViolation::InconsistentDiscriminatedSpec {
                section: "spec.authz",
                detail: "the openfga block is required",
            });
        }
    }
}

fn validate_openfga(openfga: &OpenFgaDependencySpec, violations: &mut Vec<ValidationViolation>) {
    validate_resource_name(
        &openfga.service_name,
        "spec.authz.openfga.serviceName",
        violations,
    );
    if !matches!(openfga.scheme.as_str(), "http" | "https") {
        violations.push(ValidationViolation::InconsistentDiscriminatedSpec {
            section: "spec.authz.openfga.scheme",
            detail: "scheme must be 'http' or 'https'",
        });
    }
    if openfga.port == 0 {
        violations.push(ValidationViolation::OutOfRange {
            field: "spec.authz.openfga.port",
            min: 1,
            max: u64::from(u16::MAX),
            actual: 0,
        });
    }
    if let Some(secret_ref) = &openfga.auth_secret_ref {
        validate_resource_name(
            &secret_ref.name,
            "spec.authz.openfga.authSecretRef.name",
            violations,
        );
        if secret_ref.key.trim().is_empty() {
            violations.push(ValidationViolation::InconsistentDiscriminatedSpec {
                section: "spec.authz.openfga.authSecretRef.key",
                detail: "key must not be empty",
            });
        }
    }
    if let Some(consistency) = openfga.consistency.as_deref() {
        if !matches!(consistency, "higher_consistency" | "minimize_latency") {
            violations.push(ValidationViolation::InconsistentDiscriminatedSpec {
                section: "spec.authz.openfga.consistency",
                detail: "consistency must be 'higher_consistency' or 'minimize_latency'",
            });
        }
    }
}

fn validate_broker(broker: &BrokerSpec, violations: &mut Vec<ValidationViolation>) {
    if !broker.enabled {
        return;
    }
    if broker.data_dir.trim().is_empty() {
        violations.push(ValidationViolation::InconsistentDiscriminatedSpec {
            section: "spec.broker.dataDir",
            detail: "dataDir must not be empty when broker is enabled",
        });
    }
    let Some(kms) = &broker.kms else {
        violations.push(ValidationViolation::InconsistentDiscriminatedSpec {
            section: "spec.broker.kms",
            detail: "kms configuration is required when broker.enabled=true",
        });
        return;
    };
    match (kms.provider, &kms.scaleway, &kms.vault) {
        (BrokerKmsProviderKind::Scaleway, Some(scw), None) => {
            if Url::parse(scw.base_url.trim()).is_err() {
                violations.push(ValidationViolation::InconsistentDiscriminatedSpec {
                    section: "spec.broker.kms.scaleway.baseUrl",
                    detail: "baseUrl must be a valid URL",
                });
            }
            if scw.region.trim().is_empty() {
                violations.push(ValidationViolation::InconsistentDiscriminatedSpec {
                    section: "spec.broker.kms.scaleway.region",
                    detail: "region must not be empty",
                });
            }
            if scw.project_id.trim().is_empty() {
                violations.push(ValidationViolation::InconsistentDiscriminatedSpec {
                    section: "spec.broker.kms.scaleway.projectId",
                    detail: "projectId must not be empty",
                });
            }
            validate_resource_name(
                &scw.auth_secret_ref.name,
                "spec.broker.kms.scaleway.authSecretRef.name",
                violations,
            );
            if scw.auth_secret_ref.key.trim().is_empty() {
                violations.push(ValidationViolation::InconsistentDiscriminatedSpec {
                    section: "spec.broker.kms.scaleway.authSecretRef.key",
                    detail: "key must not be empty",
                });
            }
        }
        (BrokerKmsProviderKind::Vault, None, Some(vault)) => {
            if Url::parse(vault.base_url.trim()).is_err() {
                violations.push(ValidationViolation::InconsistentDiscriminatedSpec {
                    section: "spec.broker.kms.vault.baseUrl",
                    detail: "baseUrl must be a valid URL",
                });
            }
            if vault.mount.trim().is_empty() {
                violations.push(ValidationViolation::InconsistentDiscriminatedSpec {
                    section: "spec.broker.kms.vault.mount",
                    detail: "mount must not be empty",
                });
            }
            validate_resource_name(
                &vault.auth_secret_ref.name,
                "spec.broker.kms.vault.authSecretRef.name",
                violations,
            );
            if vault.auth_secret_ref.key.trim().is_empty() {
                violations.push(ValidationViolation::InconsistentDiscriminatedSpec {
                    section: "spec.broker.kms.vault.authSecretRef.key",
                    detail: "key must not be empty",
                });
            }
        }
        (BrokerKmsProviderKind::Local, None, None) => {}
        _ => violations.push(ValidationViolation::InconsistentDiscriminatedSpec {
            section: "spec.broker.kms",
            detail: "provider must match the populated scaleway/vault block exclusively",
        }),
    }
}

fn validate_secrets(secrets: &SecretsSpec, violations: &mut Vec<ValidationViolation>) {
    match (secrets.mode, &secrets.external_secrets, &secrets.yolo) {
        (SecretProviderMode::ExternalSecrets, Some(eso), None) => {
            match (&eso.external_secret_name, &eso.managed) {
                (Some(name), None) => {
                    validate_resource_name(
                        name,
                        "spec.secrets.externalSecrets.externalSecretName",
                        violations,
                    );
                }
                (None, Some(managed)) => {
                    validate_resource_name(
                        &managed.secret_store_ref.name,
                        "spec.secrets.externalSecrets.managed.secretStoreRef.name",
                        violations,
                    );
                    if let Some(target) = managed.target_secret_name.as_deref() {
                        validate_resource_name(
                            target,
                            "spec.secrets.externalSecrets.managed.targetSecretName",
                            violations,
                        );
                    }
                }
                _ => violations.push(ValidationViolation::InconsistentDiscriminatedSpec {
                    section: "spec.secrets.externalSecrets",
                    detail: "exactly one of externalSecretName or managed must be set",
                }),
            }
            if let Some(pool_secret) = eso.clustering_keypool_secret_name.as_deref() {
                validate_resource_name(
                    pool_secret,
                    "spec.secrets.externalSecrets.clusteringKeypoolSecretName",
                    violations,
                );
            }
            if let Some(apns) = &eso.apns_secret_ref {
                validate_resource_name(
                    &apns.secret_name,
                    "spec.secrets.externalSecrets.apnsSecretRef.secretName",
                    violations,
                );
            }
            for extra in &eso.extra_secret_refs {
                validate_resource_name(
                    extra,
                    "spec.secrets.externalSecrets.extraSecretRefs",
                    violations,
                );
            }
        }
        (SecretProviderMode::Yolo, None, maybe_yolo) => {
            if let Some(yolo) = maybe_yolo {
                if let Some(name) = yolo.secret_name.as_deref() {
                    validate_resource_name(name, "spec.secrets.yolo.secretName", violations);
                }
                for extra in &yolo.extra_secret_refs {
                    validate_resource_name(extra, "spec.secrets.yolo.extraSecretRefs", violations);
                }
            }
        }
        _ => violations.push(ValidationViolation::InconsistentDiscriminatedSpec {
            section: "spec.secrets",
            detail: "mode must match the populated externalSecrets or yolo block exclusively",
        }),
    }
}

fn validate_numeric_knobs(spec: &WaddleServerSpec, violations: &mut Vec<ValidationViolation>) {
    if !(1..=WS_KEEPALIVE_MAX_INTERVAL_SECS).contains(&spec.ws_keepalive.interval_secs) {
        violations.push(ValidationViolation::OutOfRange {
            field: "spec.wsKeepalive.intervalSecs",
            min: 1,
            max: WS_KEEPALIVE_MAX_INTERVAL_SECS,
            actual: spec.ws_keepalive.interval_secs,
        });
    }
    if !(1..=WS_KEEPALIVE_MAX_MISS_LIMIT).contains(&spec.ws_keepalive.miss_limit) {
        violations.push(ValidationViolation::OutOfRange {
            field: "spec.wsKeepalive.missLimit",
            min: 1,
            max: WS_KEEPALIVE_MAX_MISS_LIMIT,
            actual: spec.ws_keepalive.miss_limit,
        });
    }
    if !(1..=MAX_INGRESS_KNOB).contains(&spec.ingress.retry_attempts) {
        violations.push(ValidationViolation::OutOfRange {
            field: "spec.ingress.retryAttempts",
            min: 1,
            max: u64::from(MAX_INGRESS_KNOB),
            actual: u64::from(spec.ingress.retry_attempts),
        });
    }
}

fn validate_ingress_routing(
    ingress: &crate::server_config::IngressSpec,
    violations: &mut Vec<ValidationViolation>,
) {
    if !ingress.enabled {
        return;
    }

    match &ingress.gateway_ref {
        Some(gw) => {
            validate_resource_name(&gw.name, "spec.ingress.gatewayRef.name", violations);
            validate_resource_name(
                &gw.namespace,
                "spec.ingress.gatewayRef.namespace",
                violations,
            );
        }
        None => {
            violations.push(ValidationViolation::InconsistentDiscriminatedSpec {
                section: "spec.ingress.gatewayRef",
                detail: "gatewayRef is required when spec.ingress.enabled=true",
            });
        }
    }

    if let Some(base) = ingress.managed_base_domain.as_deref() {
        let trimmed = base.trim();
        if base != trimmed || !trimmed.contains('.') || XmppDomain::try_new(trimmed).is_err() {
            violations.push(ValidationViolation::InconsistentDiscriminatedSpec {
                section: "spec.ingress.managedBaseDomain",
                detail: "managedBaseDomain must be a valid lower-case FQDN",
            });
        }
    }

    if let Some(issuer) = ingress.tls_cluster_issuer.as_deref() {
        validate_resource_name(issuer, "spec.ingress.tlsClusterIssuer", violations);
    }

    for ip in &ingress.target_ips {
        if ip.parse::<std::net::IpAddr>().is_err() {
            violations.push(ValidationViolation::InconsistentDiscriminatedSpec {
                section: "spec.ingress.targetIps",
                detail: "targetIps entries must be valid IPv4 or IPv6 addresses",
            });
            break;
        }
    }

    for sub in &ingress.reserved_subdomains {
        let valid_label = !sub.is_empty()
            && sub.len() <= 63
            && !sub.contains('.')
            && !sub.starts_with('-')
            && !sub.ends_with('-')
            && sub
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if !valid_label {
            violations.push(ValidationViolation::InconsistentDiscriminatedSpec {
                section: "spec.ingress.reservedSubdomains",
                detail: "reservedSubdomains entries must be lower-case single DNS labels",
            });
            break;
        }
    }
}

fn validate_s3_and_s2s_and_env(spec: &WaddleServerSpec, violations: &mut Vec<ValidationViolation>) {
    if let Some(s3) = &spec.s3 {
        if s3.endpoint.trim().is_empty() || s3.bucket.trim().is_empty() {
            violations.push(ValidationViolation::IncompleteS3Config);
        }
    }

    if spec.s2s.enabled {
        match spec.s2s.config_map_name.as_deref() {
            Some(cm) => validate_resource_name(cm, "spec.s2s.configMapName", violations),
            None => violations.push(ValidationViolation::S2sRequiresConfigMap),
        }
    }

    let reserved: BTreeSet<&str> = RESERVED_OPERATOR_ENV_KEYS.iter().copied().collect();
    for key in spec.extra_env.keys() {
        if reserved.contains(key.as_str()) {
            violations.push(ValidationViolation::ReservedExtraEnvKey { key: key.clone() });
        }
    }
}

fn validate_calls(spec: &WaddleServerSpec, violations: &mut Vec<ValidationViolation>) {
    let calls = &spec.calls;
    for (field, value, min) in [
        (
            "spec.calls.maxRecordingRetentionDays",
            calls.max_recording_retention_days,
            1,
        ),
        (
            "spec.calls.minAuditRetentionDays",
            calls.min_audit_retention_days,
            1,
        ),
        (
            "spec.calls.maxGuestInvitationLifetimeSeconds",
            calls.max_guest_invitation_lifetime_seconds,
            60,
        ),
    ] {
        if let Some(actual) = value.filter(|&value| value < min) {
            violations.push(ValidationViolation::OutOfRange {
                field,
                min: u64::from(min),
                max: u64::from(u32::MAX),
                actual: u64::from(actual),
            });
        }
    }

    // Match DeploymentCallSettings::from_vars in waddle-server, which stops
    // at startup on any of these: a default that is not a whole number of
    // at least 1, an audit default below the minimum (30 when unset), and a
    // recording default above the maximum when one is set.
    let recording_default = call_retention_default(
        spec,
        DEFAULT_RECORDING_RETENTION_ENV,
        ServerCallsSpec::BUILT_IN_DEFAULT_RECORDING_RETENTION_DAYS,
    );
    match (recording_default, calls.max_recording_retention_days) {
        (Ok(default), Some(maximum)) if default > maximum => {
            violations.push(ValidationViolation::RecordingRetentionMaximumBelowDefault {
                maximum,
                default,
            });
        }
        (Err(violation), _) => violations.push(violation),
        _ => {}
    }
    let minimum = calls.effective_min_audit_retention_days();
    match call_retention_default(
        spec,
        DEFAULT_AUDIT_RETENTION_ENV,
        ServerCallsSpec::BUILT_IN_DEFAULT_AUDIT_RETENTION_DAYS,
    ) {
        Ok(default) if default < minimum => {
            violations
                .push(ValidationViolation::AuditRetentionMinimumAboveDefault { minimum, default });
        }
        Err(violation) => violations.push(violation),
        Ok(_) => {}
    }
}

fn call_retention_default(
    spec: &WaddleServerSpec,
    key: &'static str,
    built_in: u32,
) -> Result<u32, ValidationViolation> {
    match spec.extra_env.get(key) {
        None => Ok(built_in),
        Some(value) => value
            .parse::<u32>()
            .ok()
            .filter(|&number| number >= 1)
            .ok_or(ValidationViolation::InvalidCallRetentionDefault { key }),
    }
}

/// Server defaults for the limits the operator cross-checks when only one side is set.
const EXTENSION_DEFAULT_INVOCATION_TIMEOUT_MS: u32 = 45_000;
const EXTENSION_DEFAULT_HTTP_TIMEOUT_MS: u32 = 30_000;
/// Modules whose inference goes through the credential broker, never directly to a provider.
const BROKERED_INFERENCE_MODULES: &[&str] = &["ai-chatbot", "jev-judgments"];

fn validate_extensions(
    extensions: &ExtensionsSpec,
    persistence_mount_path: &str,
    violations: &mut Vec<ValidationViolation>,
) {
    let mut invalid = |detail: String| {
        violations.push(ValidationViolation::InvalidExtensions { detail });
    };

    if let Some(cache_dir) = extensions.cache_dir.as_deref() {
        let mount = persistence_mount_path.trim_end_matches('/');
        let under_mount = cache_dir
            .strip_prefix(mount)
            .is_some_and(|rest| rest.starts_with('/') && rest.len() > 1);
        if !under_mount || cache_dir.split('/').any(|part| part == "..") {
            invalid(format!(
                "cacheDir {cache_dir:?} must be an absolute path under persistence.mountPath ({persistence_mount_path})"
            ));
        }
    }

    let mut names = BTreeSet::new();
    let mut namespaces = BTreeSet::new();
    for (index, module) in extensions.modules.iter().enumerate() {
        let at = format!("modules[{index}]");
        if !names.insert(module.name.as_str()) {
            invalid(format!("{at}.name {:?} is duplicated", module.name));
        }
        if !namespaces.insert(module.namespace.as_str()) {
            invalid(format!(
                "{at}.namespace {:?} is used by more than one module",
                module.namespace
            ));
        }
        validate_extension_module(module, &at, &mut invalid);
    }
}

fn validate_extension_module(
    module: &ExtensionModuleSpec,
    at: &str,
    invalid: &mut impl FnMut(String),
) {
    let bytes = module.name.as_bytes();
    let edge_ok = |b: Option<&u8>| b.is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    if !(bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
        && edge_ok(bytes.first())
        && edge_ok(bytes.last()))
    {
        invalid(format!(
            "{at}.name {:?} must be lowercase ASCII letters, digits and interior hyphens",
            module.name
        ));
    }

    let registry = module.registry.as_str();
    let last_segment = registry.rsplit('/').next().unwrap_or(registry);
    if registry.is_empty()
        || registry.chars().any(char::is_whitespace)
        || registry.contains('@')
        || last_segment.contains(':')
    {
        invalid(format!(
            "{at}.registry must be a repository without whitespace, tag or digest; set digest separately"
        ));
    }

    let digest_ok = module.digest.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    });
    if !digest_ok {
        invalid(format!("{at}.digest must use sha256:<64 lowercase hex>"));
    } else if module
        .digest
        .bytes()
        .skip("sha256:".len())
        .all(|b| b == b'0')
    {
        invalid(format!(
            "{at}.digest must not be the all-zero placeholder digest"
        ));
    }

    let namespace = module.namespace.as_str();
    if namespace.is_empty() {
        invalid(format!("{at}.namespace must not be empty"));
    } else if namespace.starts_with("urn:xmpp:")
        || namespace.starts_with("jabber:")
        || namespace.starts_with("http://jabber.org/")
    {
        invalid(format!(
            "{at}.namespace {namespace:?} is an official XMPP namespace; Waddle-specific extensions must not use it"
        ));
    }

    let grants: BTreeSet<_> = module.capability_grants.iter().copied().collect();
    if grants.len() != module.capability_grants.len() {
        invalid(format!("{at}.capabilityGrants contains duplicates"));
    }
    let grants_http = grants.contains(&ExtensionCapabilityGrant::OutboundHttpRequest);
    if grants_http != !module.allowed_http_origins.is_empty() {
        invalid(format!(
            "{at}: outbound.http.request and allowedHttpOrigins must be set together"
        ));
    }
    for origin in &module.allowed_http_origins {
        let valid = Url::parse(origin).is_ok_and(|url| {
            url.scheme() == "https"
                && url.host_str().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.path() == "/"
                && url.query().is_none()
                && url.fragment().is_none()
                && !origin.ends_with('/')
        });
        if !valid {
            invalid(format!(
                "{at}.allowedHttpOrigins entry {origin:?} must be https://host[:port]"
            ));
        }
    }
    for room in &module.provider_room_grants {
        if room.parse::<jid::BareJid>().is_err() {
            invalid(format!(
                "{at}.providerRoomGrants entry {room:?} must be a bare JID"
            ));
        }
    }
    if let Some(config) = &module.config {
        if !config.is_object() {
            invalid(format!("{at}.config must be an object"));
        }
    }

    if let Some(observation) = &module.room_observation {
        if !grants.contains(&ExtensionCapabilityGrant::MessageObserve) {
            invalid(format!(
                "{at}.roomObservation requires the message.observe grant"
            ));
        }
        let scope = &observation.scope;
        match (scope.kind, &scope.rooms) {
            (ExtensionObservationScopeKind::Rooms, Some(rooms)) => {
                let distinct: BTreeSet<_> = rooms.iter().collect();
                if distinct.len() != rooms.len() {
                    invalid(format!(
                        "{at}.roomObservation.scope.rooms contains duplicates"
                    ));
                }
                for room in rooms {
                    if room.parse::<jid::BareJid>().is_err() {
                        invalid(format!(
                            "{at}.roomObservation.scope.rooms entry {room:?} must be a bare JID"
                        ));
                    }
                }
            }
            (ExtensionObservationScopeKind::AllHostedRooms, None) => {}
            _ => invalid(format!(
                "{at}.roomObservation.scope.rooms is required for kind rooms and forbidden for all-hosted-rooms"
            )),
        }
        if observation.generation == 0 {
            invalid(format!("{at}.roomObservation.generation must be positive"));
        }
        if observation
            .max_concurrent
            .is_some_and(|n| !(1..=64).contains(&n))
        {
            invalid(format!(
                "{at}.roomObservation.maxConcurrent must be between 1 and 64"
            ));
        }
    }

    if let Some(limits) = &module.runtime_limits {
        let invocation = limits
            .invocation_timeout_ms
            .unwrap_or(EXTENSION_DEFAULT_INVOCATION_TIMEOUT_MS);
        let http = limits
            .http_timeout_ms
            .unwrap_or(EXTENSION_DEFAULT_HTTP_TIMEOUT_MS);
        if http > invocation {
            invalid(format!(
                "{at}.runtimeLimits.httpTimeoutMs ({http}) must not exceed invocationTimeoutMs ({invocation}); the server defaults are {EXTENSION_DEFAULT_HTTP_TIMEOUT_MS} and {EXTENSION_DEFAULT_INVOCATION_TIMEOUT_MS}"
            ));
        }
    }

    if BROKERED_INFERENCE_MODULES.contains(&module.name.as_str()) {
        let name = &module.name;
        if module
            .config
            .as_ref()
            .and_then(serde_json::Value::as_object)
            .is_some_and(|config| config.contains_key("api_key"))
        {
            invalid(format!(
                "{at} {name} uses brokered inference and must not configure plaintext api_key"
            ));
        }
        if grants_http || !module.allowed_http_origins.is_empty() {
            invalid(format!(
                "{at} {name} uses brokered inference and must not grant outbound.http.request or declare allowedHttpOrigins"
            ));
        }
        if name == "ai-chatbot"
            && module
                .config
                .as_ref()
                .and_then(|config| config.get("model"))
                .is_none()
        {
            invalid(format!("{at}.config.model is required for ai-chatbot"));
        }
        if name == "jev-judgments"
            && module
                .room_observation
                .as_ref()
                .is_some_and(|o| o.scope.kind == ExtensionObservationScopeKind::AllHostedRooms)
        {
            invalid(format!(
                "{at} jev-judgments must use explicit rooms scope and reject all-hosted-rooms"
            ));
        }
    }
}

fn validate_resource_name(
    raw: &str,
    field: &'static str,
    violations: &mut Vec<ValidationViolation>,
) {
    if ResourceName::try_new(raw).is_err() {
        violations.push(ValidationViolation::InvalidResourceName { field });
    }
}

#[cfg(test)]
mod tests {
    use kube::CustomResourceExt;
    use serde_json::Value;

    use crate::dependencies::{
        AuthzBackendKind, AuthzSpec, BrokerKmsProviderKind, BrokerKmsSpec, BrokerSpec,
        CloudNativePgSource, ExtensionsSpec, ExternalPostgresSource, OpenFgaDependencySpec,
        PostgresDependencySpec, PostgresSourceMode, RestrictedRuntimeRolesSpec,
        RestrictedRuntimeSpec, ScalewayKmsSpec, SecretKeyRef, StorageBackendKind, StorageSpec,
        TursoStorageSpec,
    };
    use crate::secrets::{
        EsoApiVersion, ExternalSecretsSpec, SecretProviderMode, SecretsSpec, YoloSecretsSpec,
    };
    use crate::server_config::{
        ClusteringSpec, DeploymentIdentitySpec, ImageSpec, PersistenceAccessMode, PersistenceSpec,
        S2sSpec, S3StorageSpec, ShutdownSpec, UpdateStrategyKind, WsKeepaliveSpec, XmppSpec,
    };
    use crate::waddle_server::{WaddleServer, WaddleServerSpec};

    use super::*;

    const SAMPLE_UUID: &str = "b90424f8-22ca-40bb-a24e-551d171c7b84";

    fn valid_postgres_eso_spec() -> WaddleServerSpec {
        WaddleServerSpec {
            replicas: Some(1),
            mode: crate::server_config::ServerMode::HomeServer,
            base_url: "https://xmpp.waddle.social".to_owned(),
            image: ImageSpec::default(),
            xmpp: XmppSpec {
                enabled: true,
                domain: "waddle.social".to_owned(),
                public_websocket_url: Some("wss://xmpp.waddle.social/ws".to_owned()),
                tls_secret_name: None,
                native_auth_enabled: true,
                registration_enabled: false,
            },
            storage: StorageSpec {
                backend: StorageBackendKind::Postgres,
                turso: None,
                postgres: Some(PostgresDependencySpec {
                    mode: PostgresSourceMode::CloudNativePg,
                    cnpg: Some(CloudNativePgSource {
                        cluster_name: "postgresql".to_owned(),
                        secret_name: None,
                        uri_key: "uri".to_owned(),
                        username_key: "username".to_owned(),
                        password_key: "password".to_owned(),
                        require_healthy: true,
                    }),
                    external: None,
                    restricted_runtime: None,
                }),
            },
            authz: AuthzSpec {
                backend: AuthzBackendKind::OpenFga,
                openfga: Some(OpenFgaDependencySpec {
                    service_name: "openfga".to_owned(),
                    port: 8080,
                    scheme: "http".to_owned(),
                    auth_secret_ref: None,
                    consistency: None,
                }),
            },
            broker: None,
            extensions: None,
            secrets: SecretsSpec {
                mode: SecretProviderMode::ExternalSecrets,
                external_secrets: Some(ExternalSecretsSpec {
                    external_secret_name: Some("waddle-runtime-secrets".to_owned()),
                    managed: None,
                    api_version: EsoApiVersion::Auto,
                    clustering_keypool_secret_name: None,
                    extra_secret_refs: Vec::new(),
                    apns_secret_ref: None,
                }),
                yolo: None,
            },
            deployment: DeploymentIdentitySpec {
                uuid: Some(SAMPLE_UUID.to_owned()),
                lineage_action: None,
            },
            clustering: ClusteringSpec::default(),
            update_strategy: UpdateStrategyKind::Recreate,
            shutdown: ShutdownSpec::default(),
            s3: None,
            persistence: PersistenceSpec::default(),
            s2s: S2sSpec::default(),
            telemetry: crate::server_config::TelemetrySpec::default(),
            ws_keepalive: WsKeepaliveSpec::default(),
            ingress: crate::server_config::IngressSpec::default(),
            calls: ServerCallsSpec::default(),
            rust_log: "info".to_owned(),
            extra_env: std::collections::BTreeMap::new(),
            service: crate::server_config::ServiceSpec::default(),
            probes: crate::server_config::ProbesSpec::default(),
            resources: crate::server_config::ResourceRequirementsSpec::default(),
            pdb: crate::server_config::PodDisruptionBudgetSpec::default(),
            network_policy: crate::server_config::NetworkPolicySpec::default(),
            pod_anti_affinity: crate::server_config::PodAntiAffinitySpec::default(),
            node_selector: std::collections::BTreeMap::new(),
            pod_annotations: std::collections::BTreeMap::new(),
            pod_labels: std::collections::BTreeMap::new(),
        }
    }

    fn valid_turso_openfga_broker_spec() -> WaddleServerSpec {
        let mut spec = valid_postgres_eso_spec();
        spec.deployment.uuid = None;
        spec.storage = StorageSpec {
            backend: StorageBackendKind::Turso,
            turso: Some(TursoStorageSpec {
                data_dir: "/var/lib/waddle/tenants".to_owned(),
            }),
            postgres: None,
        };
        spec.authz = AuthzSpec {
            backend: AuthzBackendKind::OpenFga,
            openfga: Some(OpenFgaDependencySpec {
                service_name: "openfga".to_owned(),
                port: 8080,
                scheme: "http".to_owned(),
                auth_secret_ref: Some(SecretKeyRef {
                    name: "openfga-auth".to_owned(),
                    key: "token".to_owned(),
                }),
                consistency: Some("higher_consistency".to_owned()),
            }),
        };
        spec.broker = Some(BrokerSpec {
            enabled: true,
            data_dir: "/var/lib/waddle/broker".to_owned(),
            admission_db: None,
            kms: Some(BrokerKmsSpec {
                provider: BrokerKmsProviderKind::Scaleway,
                scaleway: Some(ScalewayKmsSpec {
                    base_url: "https://api.scaleway.com".to_owned(),
                    region: "fr-par".to_owned(),
                    project_id: "11111111-2222-3333-4444-555555555555".to_owned(),
                    auth_secret_ref: SecretKeyRef {
                        name: "scaleway-kms-secret".to_owned(),
                        key: "auth-token".to_owned(),
                    },
                    root_key_id: None,
                }),
                vault: None,
            }),
            cell_spiffe_id: Some("spiffe://waddle.social/cell/waddle-next".to_owned()),
        });
        spec.extensions = Some(ExtensionsSpec {
            enabled: true,
            cache_dir: None,
            modules: Vec::new(),
        });
        spec
    }

    fn walk_schema_rejecting_non_structural(node: &Value, path: &str) {
        if let Some(obj) = node.as_object() {
            assert!(
                !obj.contains_key("oneOf"),
                "CRD schema at {path} must not contain non-structural oneOf"
            );
            assert!(
                !obj.contains_key("anyOf"),
                "CRD schema at {path} must not contain anyOf"
            );
            assert_ne!(
                obj.get("additionalProperties").and_then(Value::as_bool),
                Some(false),
                "CRD schema at {path} must not emit additionalProperties: false"
            );
            for (k, v) in obj {
                walk_schema_rejecting_non_structural(v, &format!("{path}.{k}"));
            }
        } else if let Some(arr) = node.as_array() {
            for (idx, item) in arr.iter().enumerate() {
                walk_schema_rejecting_non_structural(item, &format!("{path}[{idx}]"));
            }
        }
    }

    #[test]
    fn crd_schema_is_structural_and_under_etcd_size_budget() {
        let crd = WaddleServer::crd();
        let json_val = serde_json::to_value(&crd).expect("CRD serializes to JSON");
        walk_schema_rejecting_non_structural(&json_val, "$");

        let yaml = serde_yaml_ng::to_string(&crd).expect("CRD serializes to YAML");
        assert!(
            yaml.len() < 200 * 1024,
            "CRD YAML size ({} bytes) exceeds 200 KiB budget",
            yaml.len()
        );
    }

    #[test]
    fn cel_accepts_turso_openfga_broker_and_enforces_single_writer_and_discriminators() {
        let valid_turso = WaddleServer::new("waddle-next", valid_turso_openfga_broker_spec());
        assert!(
            valid_turso.validate_cel().is_ok(),
            "valid Turso+OpenFGA+Broker spec must pass CEL: {:?}",
            valid_turso.validate_cel()
        );
        assert!(
            validate_spec(&valid_turso.spec).is_ok(),
            "valid Turso+OpenFGA+Broker spec must pass pure validation"
        );

        let mut bad_replicas = valid_turso_openfga_broker_spec();
        bad_replicas.replicas = Some(2);
        assert!(
            WaddleServer::new("bad-turso-replicas", bad_replicas.clone())
                .validate_cel()
                .is_err(),
            "Turso with replicas=2 must be rejected by CEL"
        );
        assert!(validate_spec(&bad_replicas)
            .expect_err("Turso replicas=2 must fail")
            .violations()
            .contains(&ValidationViolation::TursoSingleWriterViolation));

        let mut bad_strategy = valid_turso_openfga_broker_spec();
        bad_strategy.update_strategy = UpdateStrategyKind::RollingUpdate;
        bad_strategy.persistence.allow_unsafe_rwo_scale = true;
        assert!(
            WaddleServer::new("bad-turso-rolling", bad_strategy)
                .validate_cel()
                .is_err(),
            "Turso with RollingUpdate must be rejected by CEL"
        );

        let mut mismatched_storage = valid_turso_openfga_broker_spec();
        mismatched_storage.storage.backend = StorageBackendKind::Postgres;
        assert!(
            WaddleServer::new("bad-storage", mismatched_storage)
                .validate_cel()
                .is_err(),
            "Postgres backend without postgres block must be rejected by CEL"
        );

        let mut missing_openfga = valid_turso_openfga_broker_spec();
        missing_openfga.authz.openfga = None;
        assert!(
            WaddleServer::new("bad-authz", missing_openfga)
                .validate_cel()
                .is_err(),
            "OpenFga backend without openfga block must be rejected by CEL"
        );
    }

    #[test]
    fn cel_accepts_valid_spec_and_enforces_immutable_secret_mode() {
        let valid = WaddleServer::new("prod", valid_postgres_eso_spec());
        assert!(
            valid.validate_cel().is_ok(),
            "valid ESO spec should pass CEL: {:?}",
            valid.validate_cel()
        );

        let mut flipped = valid.clone();
        flipped.spec.secrets = SecretsSpec {
            mode: SecretProviderMode::Yolo,
            external_secrets: None,
            yolo: Some(YoloSecretsSpec::default()),
        };
        assert!(
            flipped.validate_cel_update(&valid).is_err(),
            "changing secrets.mode must be rejected by CEL immutable rule"
        );
    }

    #[test]
    fn cel_rejects_yolo_with_clustering_and_rolling_update_with_rwo() {
        let mut yolo_cluster = valid_postgres_eso_spec();
        yolo_cluster.secrets = SecretsSpec {
            mode: SecretProviderMode::Yolo,
            external_secrets: None,
            yolo: Some(YoloSecretsSpec::default()),
        };
        yolo_cluster.clustering.enabled = true;
        yolo_cluster.s3 = Some(S3StorageSpec {
            endpoint: "https://r2.example.com".to_owned(),
            bucket: "waddle".to_owned(),
        });
        assert!(
            WaddleServer::new("bad-yolo", yolo_cluster)
                .validate_cel()
                .is_err(),
            "YOLO + clustering must be rejected by CEL"
        );

        let mut rwo_rolling = valid_postgres_eso_spec();
        rwo_rolling.update_strategy = UpdateStrategyKind::RollingUpdate;
        assert!(
            WaddleServer::new("bad-rwo", rwo_rolling)
                .validate_cel()
                .is_err(),
            "RollingUpdate with RWO PVC must be rejected by CEL"
        );
    }

    #[test]
    fn validates_default_eso_spec_and_computes_shutdown_floor() {
        let validated =
            validate_spec(&valid_postgres_eso_spec()).expect("default ESO spec is valid");
        assert_eq!(validated.effective_replicas, 1);
        assert_eq!(
            validated.termination_grace_period_seconds, 52,
            "default shutdown floor must equal 5 + 30 + 5 + 5 + 2 + 5 = 52"
        );
    }

    #[test]
    fn rejects_shutdown_grace_below_floor() {
        let mut spec = valid_postgres_eso_spec();
        spec.shutdown.termination_grace_period_seconds = Some(51);
        let err = validate_spec(&spec).expect_err("grace below 52s must fail");
        assert!(
            err.violations()
                .contains(&ValidationViolation::TerminationGraceBelowFloor {
                    configured: 51,
                    minimum_floor: 52,
                }),
            "unexpected violations: {:?}",
            err.violations()
        );
    }

    #[test]
    fn rejects_yolo_clustering_and_multi_replica() {
        let mut spec = valid_postgres_eso_spec();
        spec.secrets = SecretsSpec {
            mode: SecretProviderMode::Yolo,
            external_secrets: None,
            yolo: Some(YoloSecretsSpec::default()),
        };
        spec.replicas = Some(2);
        let err = validate_spec(&spec).expect_err("YOLO multi-replica must fail");
        assert!(err
            .violations()
            .contains(&ValidationViolation::YoloForbidsClusteringOrMultiReplica));
    }

    #[test]
    fn validates_clustering_keypool_headroom_and_shared_storage() {
        let mut spec = valid_postgres_eso_spec();
        spec.replicas = Some(2);
        spec.clustering.enabled = true;
        spec.clustering.enrolled_key_count = 3; // needs 2 + 1 (RollingUpdate) + 1 = 4
        spec.update_strategy = UpdateStrategyKind::RollingUpdate;
        spec.persistence.enabled = false;
        spec.s3 = Some(S3StorageSpec {
            endpoint: "https://r2.example.com".to_owned(),
            bucket: "waddle".to_owned(),
        });
        let err = validate_spec(&spec).expect_err("insufficient keypool must fail");
        assert!(err
            .violations()
            .contains(&ValidationViolation::InsufficientClusteringKeypool {
                enrolled: 3,
                required: 4
            }));

        spec.clustering.enrolled_key_count = 4;
        assert!(
            validate_spec(&spec).is_ok(),
            "clustered spec with 4 keys and S3 should validate"
        );
    }

    #[test]
    fn validates_restricted_runtime_and_forbids_lineage_action() {
        let mut spec = valid_postgres_eso_spec();
        spec.deployment.lineage_action = Some("enroll".to_owned());
        if let Some(pg) = spec.storage.postgres.as_mut() {
            pg.restricted_runtime = Some(RestrictedRuntimeSpec {
                enabled: true,
                release_git_sha: "badsha".to_owned(),
                schema: "public".to_owned(),
                database_host: "postgresql-rw".to_owned(),
                database_port: 5432,
                database_name: "waddle".to_owned(),
                ca_secret_name: "postgresql-ca".to_owned(),
                ca_secret_key: "ca.crt".to_owned(),
                runtime_credential_secret: "waddle-runtime-db".to_owned(),
                runtime_credential_key: "password".to_owned(),
                handoff_config_map_name: "waddle-server-runtime-handoff".to_owned(),
                roles: RestrictedRuntimeRolesSpec {
                    migrator_login: "waddle_migrator".to_owned(),
                    schema_owner: "waddle_owner".to_owned(),
                    runtime_login: "waddle_runtime".to_owned(),
                    attestor_installer_login: "waddle_attestor_installer".to_owned(),
                    attestor_definer_role: "waddle_attestor_definer".to_owned(),
                    attestor_schema: "waddle_attestor".to_owned(),
                },
            });
        }
        let err = validate_spec(&spec).expect_err("bad sha + lineage action must fail");
        assert!(err
            .violations()
            .contains(&ValidationViolation::LineageActionForbiddenInRestrictedRuntime));
        assert!(err
            .violations()
            .iter()
            .any(|v| matches!(v, ValidationViolation::InvalidRestrictedRuntime { .. })));
    }

    #[test]
    fn rejects_bound_variables_in_extra_env_even_without_calls_bounds() {
        let mut spec = valid_postgres_eso_spec();
        let keys = [
            "WADDLE_CALLS_MAX_RECORDING_RETENTION_DAYS",
            "WADDLE_AUDIT_RETENTION_MIN_DAYS",
            "WADDLE_CALLS_MAX_GUEST_INVITATION_LIFETIME_SECONDS",
        ];
        for key in keys {
            spec.extra_env.insert(key.to_owned(), "100".to_owned());
        }
        let report = validate_spec(&spec).expect_err("bounds must use spec.calls");
        for key in keys {
            assert!(report
                .violations()
                .contains(&ValidationViolation::ReservedExtraEnvKey {
                    key: key.to_owned(),
                }));
        }
    }

    #[test]
    fn retention_defaults_the_server_would_refuse_are_refused_without_bounds() {
        let mut spec = valid_postgres_eso_spec();
        spec.extra_env
            .insert(DEFAULT_AUDIT_RETENTION_ENV.to_owned(), "10".to_owned());
        spec.extra_env
            .insert(DEFAULT_RECORDING_RETENTION_ENV.to_owned(), "0".to_owned());
        let report = validate_spec(&spec).expect_err("the server would not start");
        assert!(report.violations().contains(
            &ValidationViolation::AuditRetentionMinimumAboveDefault {
                minimum: 30,
                default: 10,
            }
        ));
        assert!(report
            .violations()
            .contains(&ValidationViolation::InvalidCallRetentionDefault {
                key: DEFAULT_RECORDING_RETENTION_ENV,
            }));
    }

    #[test]
    fn calls_bounds_must_include_effective_defaults() {
        let mut spec = valid_postgres_eso_spec();
        spec.calls = ServerCallsSpec {
            max_recording_retention_days: Some(90),
            min_audit_retention_days: Some(365),
            max_guest_invitation_lifetime_seconds: Some(60),
        };
        assert!(validate_spec(&spec).is_ok());
        WaddleServer::new("valid-calls", spec.clone())
            .validate_cel()
            .expect("valid calls bounds pass CEL");

        spec.calls.max_recording_retention_days = Some(89);
        spec.calls.min_audit_retention_days = Some(366);
        let report = validate_spec(&spec).expect_err("bounds must include built-in defaults");
        assert!(report.violations().contains(
            &ValidationViolation::RecordingRetentionMaximumBelowDefault {
                maximum: 89,
                default: 90,
            }
        ));
        assert!(report.violations().contains(
            &ValidationViolation::AuditRetentionMinimumAboveDefault {
                minimum: 366,
                default: 365,
            }
        ));

        spec.extra_env
            .insert(DEFAULT_RECORDING_RETENTION_ENV.to_owned(), "89".to_owned());
        spec.extra_env
            .insert(DEFAULT_AUDIT_RETENTION_ENV.to_owned(), "366".to_owned());
        assert!(
            validate_spec(&spec).is_ok(),
            "bounds include explicit defaults"
        );

        spec.extra_env
            .insert(DEFAULT_RECORDING_RETENTION_ENV.to_owned(), "90".to_owned());
        spec.extra_env
            .insert(DEFAULT_AUDIT_RETENTION_ENV.to_owned(), "365".to_owned());
        let report = validate_spec(&spec).expect_err("bounds must include explicit defaults");
        assert!(report.violations().contains(
            &ValidationViolation::RecordingRetentionMaximumBelowDefault {
                maximum: 89,
                default: 90,
            }
        ));
        assert!(report.violations().contains(
            &ValidationViolation::AuditRetentionMinimumAboveDefault {
                minimum: 366,
                default: 365,
            }
        ));
    }

    #[test]
    fn call_retention_defaults_must_be_positive_whole_numbers_when_bounded() {
        let mut spec = valid_postgres_eso_spec();
        spec.calls.max_recording_retention_days = Some(90);
        spec.calls.min_audit_retention_days = Some(30);
        for value in ["", "not a number", "1.5", "-1", "0", "4294967296", " 90"] {
            for key in [DEFAULT_RECORDING_RETENTION_ENV, DEFAULT_AUDIT_RETENTION_ENV] {
                spec.extra_env.insert(key.to_owned(), value.to_owned());
            }
            let report = validate_spec(&spec).expect_err("invalid default must be refused");
            for key in [DEFAULT_RECORDING_RETENTION_ENV, DEFAULT_AUDIT_RETENTION_ENV] {
                assert!(
                    report
                        .violations()
                        .contains(&ValidationViolation::InvalidCallRetentionDefault { key }),
                    "{key} with {value:?}"
                );
            }
        }
    }

    #[test]
    fn calls_bound_fields_enforce_their_minimum_values() {
        let mut spec = valid_postgres_eso_spec();
        spec.calls = ServerCallsSpec {
            max_recording_retention_days: Some(1),
            min_audit_retention_days: Some(1),
            max_guest_invitation_lifetime_seconds: Some(60),
        };
        spec.extra_env
            .insert(DEFAULT_RECORDING_RETENTION_ENV.to_owned(), "1".to_owned());
        assert!(validate_spec(&spec).is_ok());
        WaddleServer::new("valid-calls", spec.clone())
            .validate_cel()
            .expect("minimum calls bounds pass CEL");

        spec.calls.max_recording_retention_days = Some(0);
        spec.calls.min_audit_retention_days = Some(0);
        spec.calls.max_guest_invitation_lifetime_seconds = Some(59);
        assert!(WaddleServer::new("invalid-calls", spec.clone())
            .validate_cel()
            .is_err());
        let report = validate_spec(&spec).expect_err("calls bounds below minimum must be refused");
        for (field, min, actual) in [
            ("spec.calls.maxRecordingRetentionDays", 1, 0),
            ("spec.calls.minAuditRetentionDays", 1, 0),
            ("spec.calls.maxGuestInvitationLifetimeSeconds", 60, 59),
        ] {
            assert!(report
                .violations()
                .contains(&ValidationViolation::OutOfRange {
                    field,
                    min,
                    max: u64::from(u32::MAX),
                    actual,
                }));
        }
    }

    #[test]
    fn rejects_reserved_extra_env_and_bad_keepalive_and_zero_digest() {
        let mut spec = valid_postgres_eso_spec();
        spec.extra_env
            .insert("WADDLE_SESSION_KEY".to_owned(), "oops".to_owned());
        spec.extra_env
            .insert("WADDLE_SCW_KMS_AUTH_TOKEN".to_owned(), "oops".to_owned());
        spec.ws_keepalive.interval_secs = 121;
        spec.image.digest = Some(
            "sha256:0000000000000000000000000000000000000000000000000000000000000000".to_owned(),
        );
        spec.persistence.access_modes = vec![PersistenceAccessMode::ReadWriteMany];
        spec.update_strategy = UpdateStrategyKind::RollingUpdate;

        let err = validate_spec(&spec).expect_err("reserved key and out of range must fail");
        assert!(err
            .violations()
            .contains(&ValidationViolation::ReservedExtraEnvKey {
                key: "WADDLE_SESSION_KEY".to_owned()
            }));
        assert!(err
            .violations()
            .contains(&ValidationViolation::ReservedExtraEnvKey {
                key: "WADDLE_SCW_KMS_AUTH_TOKEN".to_owned()
            }));
        assert!(err.violations().contains(&ValidationViolation::OutOfRange {
            field: "spec.wsKeepalive.intervalSecs",
            min: 1,
            max: 120,
            actual: 121
        }));
        assert!(err
            .violations()
            .contains(&ValidationViolation::InvalidImageDigest));
    }

    #[test]
    fn allows_yolo_single_node_without_deployment_uuid_in_spec() {
        let mut spec = valid_postgres_eso_spec();
        spec.deployment.uuid = None;
        spec.secrets = SecretsSpec {
            mode: SecretProviderMode::Yolo,
            external_secrets: None,
            yolo: Some(YoloSecretsSpec::default()),
        };
        spec.storage = StorageSpec {
            backend: StorageBackendKind::Postgres,
            turso: None,
            postgres: Some(PostgresDependencySpec {
                mode: PostgresSourceMode::External,
                cnpg: None,
                external: Some(ExternalPostgresSource {
                    secret_name: "pg-secret".to_owned(),
                    uri_key: "uri".to_owned(),
                    service_name: Some("pg-rw".to_owned()),
                }),
                restricted_runtime: None,
            }),
        };
        spec.authz = AuthzSpec {
            backend: AuthzBackendKind::OpenFga,
            openfga: Some(OpenFgaDependencySpec {
                service_name: "openfga".to_owned(),
                port: 8080,
                scheme: "http".to_owned(),
                auth_secret_ref: None,
                consistency: None,
            }),
        };
        assert!(
            validate_spec(&spec).is_ok(),
            "YOLO single node with external postgres/openfga should validate"
        );
    }
}
