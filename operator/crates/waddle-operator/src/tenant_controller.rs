use std::collections::BTreeSet;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use k8s_openapi::api::core::v1::Secret;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{Condition as KubeCondition, Time};
use kube::api::{Api, Patch, PatchParams};
use kube::runtime::controller::Action;
use kube::runtime::events::{Event, EventType, Recorder};
use kube::{Client, Resource, ResourceExt};
use serde_json::json;
use waddle_operator_crd::{
    unresolved_admins, validate_tenant_calls_against_server,
    validate_tenant_ingress_against_server, validate_tenant_spec, AuthzBackendKind,
    TenantDeletionPolicy, TenantDnsRecord, TenantSfuCompanions, WaddleServer, WaddleServerPhase,
    WaddleTenant, WaddleTenantPhase, WaddleTenantStatus, TENANT_S2S_TLS_MOUNT_ROOT,
};

use crate::error::OperatorError;
use crate::leader_election::LeadershipFence;
use crate::metrics::OperatorMetrics;
use crate::openfga_client::OpenFgaClient;
use crate::openfga_model::{authorization_model_hash, waddle_authorization_model};
use crate::resources;
use crate::tenant_dns::tenant_dns_plan;
use crate::tenant_ingress::{
    cleanup_tenant_ingress, reconcile_tenant_ingress, IngressReconcileOutcome,
};
use crate::tenant_projection::{
    apply_projection_config_map, delete_projection_config_map, find_claim_conflict,
    sync_server_tenants_config_map, withdraw_projection_config_map, ServerTenantSnapshot,
};
use crate::tenant_s2s_tls::{
    reconcile_tenant_s2s_certificate, s2s_certificate_name, S2sCertificateOutcome,
};
use crate::tenant_secrets::{load_tenant_secret_plan, secret_key_names, SecretMountRefusal};
use crate::tenant_serving;
use crate::tenant_tombstone::{
    load_tombstones, record_tombstone, remove_tombstone, TenantTombstone,
    ADOPT_RETAINED_DATA_ANNOTATION, CONFIRM_PURGED_ANNOTATION,
};

pub use crate::tenant_projection::TenantProjectionSpec;

/// Finalizer attached to `WaddleTenant` resources for projection & aggregator cleanup.
pub const TENANT_FINALIZER: &str = "waddle.social/tenant-cleanup";

const FIELD_MANAGER_TENANT_STATUS: &str = "waddle-operator-tenant-status";
const PENDING_REQUEUE_SECS: u64 = 10;
const DEGRADED_REQUEUE_SECS: u64 = 15;
const READY_REQUEUE_SECS: u64 = 300;
/// Recheck interval while a tenant's Secret is missing or incomplete.
const SECRETS_REQUEUE_SECS: u64 = 60;

/// Shared dependencies injected into every `WaddleTenant` reconciliation.
#[derive(Clone)]
pub struct TenantControllerContext {
    /// Kubernetes API client.
    pub client: Client,
    /// Shared Prometheus metrics registry.
    pub metrics: Arc<OperatorMetrics>,
    /// Optional Kubernetes event recorder.
    pub recorder: Option<Recorder>,
    /// Monotonic leader lease fence checked prior to mutating cluster state.
    pub leadership: LeadershipFence,
    /// Optional OpenFGA base URL override (used in offline tests).
    pub openfga_endpoint_override: Option<String>,
}

/// OpenFGA identifiers recorded in a tenant's status and projection.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct OpenFgaIds {
    store_id: Option<String>,
    model_id: Option<String>,
    model_hash: Option<String>,
}

impl OpenFgaIds {
    fn from_status(status: Option<&WaddleTenantStatus>) -> Self {
        let non_empty = |v: Option<&String>| v.filter(|v| !v.trim().is_empty()).cloned();
        Self {
            store_id: non_empty(status.and_then(|s| s.openfga_store_id.as_ref())),
            model_id: non_empty(status.and_then(|s| s.openfga_model_id.as_ref())),
            model_hash: non_empty(status.and_then(|s| s.openfga_model_hash.as_ref())),
        }
    }
}

/// Status fields other than `phase` and `conditions`.
#[derive(Debug, Clone, Default)]
struct TenantStatusFields {
    openfga: OpenFgaIds,
    lease_epoch: Option<u64>,
    hostnames: Vec<String>,
    dns_records: Vec<TenantDnsRecord>,
    auth_redirect_uris: Vec<String>,
    sfu_companions: Option<TenantSfuCompanions>,
}

impl TenantStatusFields {
    /// The fields of `status` carried over unchanged.
    fn carried(status: Option<&WaddleTenantStatus>) -> Self {
        Self {
            openfga: OpenFgaIds::from_status(status),
            lease_epoch: status.and_then(|s| s.lease_epoch),
            hostnames: status.map_or_else(Vec::new, |s| s.hostnames.clone()),
            dns_records: status.map_or_else(Vec::new, |s| s.dns_records.clone()),
            auth_redirect_uris: status.map_or_else(Vec::new, |s| s.auth_redirect_uris.clone()),
            sfu_companions: status.and_then(|s| s.sfu_companions.clone()),
        }
    }
}

/// Generation, timestamp and previous status shared by every condition of one reconcile.
struct ConditionScope<'a> {
    generation: i64,
    now: &'a str,
    existing: Option<&'a WaddleTenantStatus>,
}

impl ConditionScope<'_> {
    fn cond(
        &self,
        kind: &'static str,
        status: &'static str,
        reason: &str,
        message: &str,
    ) -> ConditionDraft {
        make_condition(
            kind,
            status,
            reason,
            message,
            self.generation,
            self.now,
            self.existing,
        )
    }

    fn spec_valid(&self) -> ConditionDraft {
        self.cond(
            "SpecValid",
            "True",
            "SpecValid",
            "WaddleTenant specification is valid",
        )
    }

    fn server_ready(&self, server_name: &str) -> ConditionDraft {
        self.cond(
            "ServerReady",
            "True",
            "Ready",
            &format!("WaddleServer {server_name} is Ready"),
        )
    }
}

/// Reconciles a single `WaddleTenant` resource:
/// 1. Validates the spec and ensures the `waddle.social/tenant-cleanup` finalizer.
/// 2. Waits for the referenced `WaddleServer` in the same namespace to reach `Ready`.
/// 3. Admits the tenant only when no other tenant of the server holds its `tenantId`,
///    component domains or hostnames, and no tombstone retains its `tenantId`.
/// 4. Provisions the OpenFGA store and the canonical authorization model (upgrading the
///    model whenever its hash changes) when the server uses OpenFGA.
/// 5. Writes the `waddle-tenant-<cr-name>` projection and rebuilds `<server>-tenants`.
/// 6. Reconciles ingress, publishes DNS requirements, and patches status (diff-gated).
///
/// # Errors
/// Returns [`OperatorError`] on leadership loss or unexpected Kubernetes API failures.
pub async fn reconcile_tenant(
    wt: Arc<WaddleTenant>,
    ctx: Arc<TenantControllerContext>,
) -> Result<Action, OperatorError> {
    ctx.leadership.ensure_valid()?;
    ctx.metrics.record_reconcile();

    let cr_name = resources::tenant_name(&wt)?;
    let ns = resources::tenant_namespace(&wt)?;
    let generation = wt.metadata.generation.unwrap_or(1);
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let existing = wt.status.as_ref();
    let scope = ConditionScope {
        generation,
        now: &now,
        existing,
    };

    if wt.metadata.deletion_timestamp.is_some() {
        return handle_tenant_deletion(&wt, cr_name, ns, &scope, &ctx).await;
    }

    // An invalid spec keeps the last admitted projection serving: the server keeps the
    // tenant as it was until the spec is fixed.
    if let Err(report) = validate_tenant_spec(&wt.spec) {
        let summary = report.summary();
        return report_degraded(
            &ctx,
            &wt,
            &scope,
            TenantStatusFields::carried(existing),
            "SpecInvalid",
            &summary,
            vec![scope.cond("SpecValid", "False", "SpecInvalid", &summary)],
        )
        .await;
    }

    ensure_tenant_finalizer(&ctx.client, &wt, &ctx.leadership).await?;

    let server_name = wt.spec.server_ref.name.as_str();
    let server_api: Api<WaddleServer> = Api::namespaced(ctx.client.clone(), ns);
    let Some(ws) = server_api
        .get_opt(server_name)
        .await
        .map_err(|source| OperatorError::Kube {
            context: "get referenced WaddleServer",
            source,
        })?
    else {
        return set_pending_status(
            &wt,
            &scope,
            "ServerNotFound",
            &format!("WaddleServer {server_name} not found in namespace {ns}"),
            &ctx,
        )
        .await;
    };

    let server_phase = ws.status.as_ref().map(|s| s.phase);
    if server_phase != Some(WaddleServerPhase::Ready) {
        let phase_label = server_phase.map_or("Initializing", server_phase_label);
        return set_pending_status(
            &wt,
            &scope,
            "ServerNotReady",
            &format!(
                "Waiting for WaddleServer {server_name} to reach Ready (currently {phase_label})"
            ),
            &ctx,
        )
        .await;
    }

    if let Err(err) = validate_tenant_calls_against_server(&wt.spec, &ws.spec.calls) {
        let msg = err.to_string();
        return report_degraded(
            &ctx,
            &wt,
            &scope,
            TenantStatusFields::carried(existing),
            "InvalidCalls",
            &msg,
            vec![
                scope.spec_valid(),
                scope.server_ready(server_name),
                scope.cond("CallsValid", "False", "InvalidCalls", &msg),
            ],
        )
        .await;
    }

    let resolved_ingress = match validate_tenant_ingress_against_server(&wt.spec, &ws.spec.ingress)
    {
        Ok(resolved) => resolved,
        Err(err) => {
            let msg = err.to_string();
            return report_degraded(
                &ctx,
                &wt,
                &scope,
                TenantStatusFields::carried(existing),
                "IngressInvalid",
                &msg,
                vec![
                    scope.spec_valid(),
                    scope.server_ready(server_name),
                    scope.cond("IngressReady", "False", "IngressInvalid", &msg),
                ],
            )
            .await;
        }
    };

    // Admission: claims and tombstones. A new claim another tenant holds is refused; a
    // serving tenant keeps its last admitted projection, and only a projection that
    // itself overlaps another tenant's is withdrawn.
    let snapshot = ServerTenantSnapshot::load(&ctx.client, ns, server_name).await?;
    let holds_projection = snapshot.projection_of(&wt).is_some();
    if let Some(conflict) = find_claim_conflict(&snapshot, &wt) {
        let (reason, what) = if conflict.is_hostname {
            ("HostnameConflict", "Hostname")
        } else {
            ("TenantIdConflict", "Name")
        };
        let keep = holds_projection && !conflict.held_by_me;
        let msg = format!(
            "{what} '{}' is already claimed by WaddleTenant '{}' on server '{server_name}'; {}",
            conflict.claim,
            conflict.holder,
            if keep {
                "the last admitted projection keeps serving until the claim is dropped"
            } else {
                "this tenant is not projected"
            }
        );
        if !keep {
            withdraw_projection(&ctx, ns, &wt, &ws).await?;
        }
        let carried = TenantStatusFields::carried(existing);
        return report_degraded(
            &ctx,
            &wt,
            &scope,
            TenantStatusFields {
                hostnames: if keep {
                    carried.hostnames.clone()
                } else {
                    Vec::new()
                },
                ..carried
            },
            reason,
            &msg,
            vec![
                scope.spec_valid(),
                scope.server_ready(server_name),
                scope.cond("IngressReady", "False", reason, &msg),
                scope.cond("ProjectionReady", "False", reason, &msg),
            ],
        )
        .await;
    }

    let tombstones = load_tombstones(&ctx.client, ns).await?;
    let tombstone = tombstones
        .get(&wt.spec.tenant_id)
        .filter(|t| Some(t.tenant_uid.as_str()) != wt.metadata.uid.as_deref());
    let annotation = |key: &str| {
        wt.metadata
            .annotations
            .as_ref()
            .and_then(|a| a.get(key))
            .cloned()
    };
    let mut status_fields = TenantStatusFields::carried(existing);
    // Only a tenant that does not serve yet adopts; a serving tenant ignores tombstones.
    let adopting = tombstone.filter(|_| !holds_projection);
    if let Some(tombstone) = adopting {
        let adopt = match tombstone.deletion_policy {
            TenantDeletionPolicy::Retain => {
                annotation(ADOPT_RETAINED_DATA_ANNOTATION).as_deref() == Some("true")
            }
            TenantDeletionPolicy::Purge => {
                annotation(CONFIRM_PURGED_ANNOTATION).as_deref()
                    == Some(tombstone.tenant_uid.as_str())
            }
        };
        if !adopt {
            let (reason, msg) = tombstone_refusal(tombstone);
            return report_degraded(
                &ctx,
                &wt,
                &scope,
                TenantStatusFields {
                    hostnames: Vec::new(),
                    ..status_fields
                },
                reason,
                &msg,
                vec![
                    scope.spec_valid(),
                    scope.server_ready(server_name),
                    scope.cond("ProjectionReady", "False", reason, &msg),
                ],
            )
            .await;
        }
        match tombstone.deletion_policy {
            TenantDeletionPolicy::Retain => {
                if status_fields.openfga.store_id.is_none() {
                    status_fields.openfga.store_id = tombstone.openfga_store_id.clone();
                }
            }
            TenantDeletionPolicy::Purge => {
                // A store the deletion could not remove must not be found by name and
                // reused: remove it now, before provisioning a fresh one.
                if let (false, Some(store_id), AuthzBackendKind::OpenFga) = (
                    tombstone.openfga_store_deleted,
                    tombstone.openfga_store_id.as_deref(),
                    ws.spec.authz.backend,
                ) {
                    openfga_client_for(&ctx, &ws, ns)
                        .await?
                        .delete_store(store_id)
                        .await?;
                }
                status_fields.openfga = OpenFgaIds::default();
            }
        }
    }

    let openfga_condition = if ws.spec.authz.backend == AuthzBackendKind::OpenFga {
        let previous_model = status_fields.openfga.model_id.clone();
        match provision_tenant_openfga(
            &ctx,
            &ws,
            ns,
            &wt.spec.tenant_id,
            &mut status_fields.openfga,
        )
        .await
        {
            Ok(()) => {
                if previous_model.is_some() && previous_model != status_fields.openfga.model_id {
                    publish_tenant_event(
                        ctx.recorder.as_ref(),
                        &wt,
                        EventType::Normal,
                        "OpenFgaModelUpgraded",
                        &format!(
                            "Tenant store now uses authorization model {} (canonical model hash changed)",
                            status_fields.openfga.model_id.as_deref().unwrap_or_default()
                        ),
                    )
                    .await;
                }
                scope.cond(
                    "OpenFgaReady",
                    "True",
                    "Provisioned",
                    "Tenant OpenFGA store holds the canonical authorization model",
                )
            }
            Err(err) => {
                let msg = err.to_string();
                return report_degraded(
                    &ctx,
                    &wt,
                    &scope,
                    TenantStatusFields {
                        hostnames: resolved_ingress.hostnames.clone(),
                        ..status_fields
                    },
                    "OpenFgaProvisionFailed",
                    &msg,
                    vec![
                        scope.spec_valid(),
                        scope.server_ready(server_name),
                        scope.cond("OpenFgaReady", "False", "OpenFgaProvisionFailed", &msg),
                    ],
                )
                .await;
            }
        }
    } else {
        scope.cond(
            "OpenFgaReady",
            "True",
            "NotRequired",
            "Referenced WaddleServer does not use OpenFGA",
        )
    };

    let projection = TenantProjectionSpec::for_tenant(
        &wt,
        status_fields.openfga.store_id.clone(),
        status_fields.openfga.model_id.clone(),
        resolved_ingress.hostnames.clone(),
    );
    let projection_json = serde_json::to_string_pretty(&projection)
        .map_err(|err| OperatorError::Serialization(err.to_string()))?;

    apply_projection_config_map(&ctx.client, ns, &wt, &projection_json, &ctx.leadership).await?;
    sync_server_tenants_config_map(&ctx.client, ns, server_name, Some(&ws), &ctx.leadership)
        .await?;
    if adopting.is_some() {
        remove_tombstone(&ctx.client, ns, &wt.spec.tenant_id, &ctx.leadership).await?;
        publish_tenant_event(
            ctx.recorder.as_ref(),
            &wt,
            EventType::Normal,
            "RetainedDataAdopted",
            &format!(
                "Adopted the data retained for tenant {} and cleared its tombstone",
                wt.spec.tenant_id
            ),
        )
        .await;
    }

    let projection_condition = scope.cond(
        "ProjectionReady",
        "True",
        "Synced",
        &format!(
            "Synced ConfigMap {} and {server_name}-tenants",
            resources::tenant_projection_config_map_name(cr_name),
        ),
    );

    let ingress_outcome = reconcile_tenant_ingress(
        &ctx.client,
        ns,
        &ws,
        &wt,
        &resolved_ingress,
        &ctx.leadership,
    )
    .await?;

    let dns_plan = tenant_dns_plan(&ws, &wt, &resolved_ingress);
    status_fields.lease_epoch = Some(status_fields.lease_epoch.unwrap_or(1));
    status_fields.hostnames = resolved_ingress.hostnames.clone();
    status_fields.dns_records = dns_plan.records;
    status_fields.auth_redirect_uris = dns_plan.auth_redirect_uris;

    let (mut phase, mut requeue_secs, ready_cond, tls_cond, ingress_cond, warning_event) =
        match ingress_outcome {
            IngressReconcileOutcome::Disabled => (
                WaddleTenantPhase::Ready,
                READY_REQUEUE_SECS,
                scope.cond(
                    "Ready",
                    "True",
                    "Ready",
                    "Tenant OpenFGA store and projection ConfigMap are ready",
                ),
                scope.cond(
                    "TlsReady",
                    "True",
                    "IngressDisabled",
                    "Tenant ingress management is disabled",
                ),
                scope.cond(
                    "IngressReady",
                    "True",
                    "IngressDisabled",
                    "Tenant ingress management is disabled",
                ),
                None,
            ),
            IngressReconcileOutcome::Ready {
                tls_reason,
                tls_message,
                ingress_message,
            } => (
                WaddleTenantPhase::Ready,
                READY_REQUEUE_SECS,
                scope.cond(
                    "Ready",
                    "True",
                    "Ready",
                    "Tenant OpenFGA store, projection ConfigMap, TLS, and ingress are ready",
                ),
                scope.cond("TlsReady", "True", tls_reason, &tls_message),
                scope.cond("IngressReady", "True", "Reconciled", &ingress_message),
                None,
            ),
            IngressReconcileOutcome::WaitingForCertificate { message } => (
                WaddleTenantPhase::Provisioning,
                PENDING_REQUEUE_SECS,
                scope.cond("Ready", "False", "WaitingForCertificate", &message),
                scope.cond("TlsReady", "False", "CertificateNotReady", &message),
                scope.cond("IngressReady", "False", "WaitingForCertificate", &message),
                None,
            ),
            IngressReconcileOutcome::Degraded { reason, message } => (
                WaddleTenantPhase::Degraded,
                DEGRADED_REQUEUE_SECS,
                scope.cond("Ready", "False", reason, &message),
                scope.cond("TlsReady", "False", reason, &message),
                scope.cond("IngressReady", "False", reason, &message),
                Some((reason, message)),
            ),
        };

    let mut conditions = vec![
        ready_cond,
        scope.spec_valid(),
        scope.server_ready(server_name),
        openfga_condition,
        projection_condition,
        tls_cond,
        ingress_cond,
    ];
    if let Some((status, reason, message)) = dns_plan.condition {
        conditions.push(scope.cond("DnsReady", status, reason, &message));
    }
    conditions.extend(enforcement_conditions(&wt, &scope));
    match reconcile_tenant_s2s_certificate(&ctx.client, ns, &ws, &wt, &ctx.leadership).await? {
        S2sCertificateOutcome::NotApplicable => {}
        S2sCertificateOutcome::Ready { dns_names } => conditions.push(scope.cond(
            "S2sCertificateReady",
            "True",
            "Issued",
            &format!(
                "S2S certificate {} covers {} and is mounted at {}/{}",
                s2s_certificate_name(cr_name),
                dns_names.join(", "),
                TENANT_S2S_TLS_MOUNT_ROOT,
                wt.spec.tenant_id
            ),
        )),
        S2sCertificateOutcome::Pending { message } => {
            conditions.push(scope.cond(
                "S2sCertificateReady",
                "False",
                "CertificatePending",
                &message,
            ));
            requeue_secs = requeue_secs.min(PENDING_REQUEUE_SECS);
        }
    }
    let workload = ws.metadata.name.as_deref().unwrap_or(server_name);
    let observation = tenant_serving::tenant_state(workload, ns, &wt.spec.tenant_id).await;
    observation
        .companions
        .update(&mut status_fields.sfu_companions);
    if phase == WaddleTenantPhase::Ready {
        match observation.serving {
            tenant_serving::ServingState::Serving => conditions.push(scope.cond(
                "Serving",
                "True",
                "Serving",
                "The server reports it is serving this tenant",
            )),
            tenant_serving::ServingState::NotServing => {
                let message = "The server is running but has not enabled this tenant; check the \
                               server logs for a provisioning or lineage failure"
                    .to_owned();
                phase = WaddleTenantPhase::Degraded;
                conditions[0] = scope.cond("Ready", "False", "NotServing", &message);
                conditions.push(scope.cond("Serving", "False", "NotServing", &message));
                requeue_secs = requeue_secs.min(PENDING_REQUEUE_SECS);
            }
            tenant_serving::ServingState::Unknown(reason) => {
                conditions.push(scope.cond("Serving", "Unknown", "ServerUnreachable", &reason))
            }
        }
    }
    let secrets_condition = tenant_secrets_condition(&ctx, &wt, ns, server_name, &scope).await?;
    let secrets_missing = secrets_condition
        .as_ref()
        .filter(|c| c.status == "False")
        .map(|c| (c.reason.clone(), c.message.clone()));
    let requeue_secs = if secrets_missing.is_some() {
        requeue_secs.min(SECRETS_REQUEUE_SECS)
    } else {
        requeue_secs
    };
    conditions.extend(secrets_condition);
    conditions.push(admins_resolved_condition(&wt, &snapshot.tenants, &scope));

    let status = build_tenant_status(phase, generation, status_fields, conditions)?;
    let patched = publish_status(&ctx, &wt, &status).await?;
    if let Some((reason, message)) = warning_event {
        publish_tenant_event(
            ctx.recorder.as_ref(),
            &wt,
            EventType::Warning,
            reason,
            &message,
        )
        .await;
    } else if patched && phase == WaddleTenantPhase::Ready {
        publish_tenant_event(
            ctx.recorder.as_ref(),
            &wt,
            EventType::Normal,
            "TenantReady",
            &format!(
                "WaddleTenant {} is Ready on server {server_name}",
                wt.spec.tenant_id
            ),
        )
        .await;
    }

    if let (true, Some((reason, message))) = (patched, secrets_missing) {
        publish_tenant_event(
            ctx.recorder.as_ref(),
            &wt,
            EventType::Warning,
            &reason,
            &message,
        )
        .await;
    }

    Ok(Action::requeue(Duration::from_secs(requeue_secs)))
}

/// `SecretsReady` condition of a tenant with a `spec.secretRef`: whether the Secret exists and
/// holds the files `push`, `calls.sfu` and the extension modules name. It reads the Secret's
/// key names only and never reports a value. Tenants without a `secretRef` carry no condition.
///
/// The server pod mounts the Secret as optional, so a missing Secret or key never holds the
/// pod back; the tenant simply has no such file and the server disables the feature that names
/// it. This condition is how an operator learns about it.
async fn tenant_secrets_condition(
    ctx: &TenantControllerContext,
    wt: &WaddleTenant,
    ns: &str,
    server_name: &str,
    scope: &ConditionScope<'_>,
) -> Result<Option<ConditionDraft>, OperatorError> {
    let Some(secret_ref) = &wt.spec.secret_ref else {
        return Ok(None);
    };
    let plan = load_tenant_secret_plan(&ctx.client, ns, server_name).await?;
    if let Some(refusal) = plan.refused.get(&wt.name_any()) {
        let message = match refusal {
            SecretMountRefusal::InvalidSpec => {
                "spec.secretRef is not mounted while the tenant spec is invalid".to_owned()
            }
            SecretMountRefusal::DuplicateTenantId => format!(
                "spec.secretRef is not mounted: an older WaddleTenant of the server holds tenantId {}",
                wt.spec.tenant_id
            ),
            SecretMountRefusal::SecretAlreadyUsed { holder } => format!(
                "Secret {} is not mounted: it already backs tenant {holder}, and one Secret never backs two tenants",
                secret_ref.name
            ),
        };
        return Ok(Some(scope.cond(
            "SecretsReady",
            "False",
            "SecretRefRefused",
            &message,
        )));
    }

    let secret = match Api::<Secret>::namespaced(ctx.client.clone(), ns)
        .get_opt(&secret_ref.name)
        .await
    {
        Ok(secret) => secret,
        Err(err) => {
            return Ok(Some(scope.cond(
                "SecretsReady",
                "False",
                "SecretUnreadable",
                &format!("Secret {} could not be read: {err}", secret_ref.name),
            )));
        }
    };
    let Some(secret) = secret else {
        return Ok(Some(scope.cond(
            "SecretsReady",
            "False",
            "SecretNotFound",
            &format!(
                "Secret {} not found in namespace {ns}; the tenant has no secret files until it exists",
                secret_ref.name
            ),
        )));
    };
    let present = secret_key_names(&secret);
    let missing: Vec<String> = wt
        .spec
        .required_secret_keys()
        .into_iter()
        .filter(|key| !present.contains(key))
        .collect();
    if missing.is_empty() {
        return Ok(Some(scope.cond(
            "SecretsReady",
            "True",
            "Mounted",
            &format!(
                "Secret {} holds every file the tenant names and is mounted at {}",
                secret_ref.name,
                wt.spec.tenant_secret_dir()
            ),
        )));
    }
    Ok(Some(scope.cond(
        "SecretsReady",
        "False",
        "SecretKeysMissing",
        &format!(
            "Secret {} lacks the keys {}; features that name them have no credentials",
            secret_ref.name,
            missing.join(", ")
        ),
    )))
}

const fn server_phase_label(phase: WaddleServerPhase) -> &'static str {
    match phase {
        WaddleServerPhase::Initializing => "Initializing",
        WaddleServerPhase::Pending => "Pending",
        WaddleServerPhase::Provisioning => "Provisioning",
        WaddleServerPhase::Reconciling => "Reconciling",
        WaddleServerPhase::Ready => "Ready",
        WaddleServerPhase::Degraded => "Degraded",
        WaddleServerPhase::Failed => "Failed",
        WaddleServerPhase::Terminating => "Terminating",
    }
}

/// `AdminsResolved` condition: every `spec.admins` entry is an account of this tenant or of
/// a sibling `WaddleTenant` of the same server, whose own accounts authenticate it. An
/// entry at any other domain is inert (the server admits nobody for it), so the condition
/// is `False` with reason `UnresolvedAdminHome` and names the entries. Federated
/// (remote) administrators are not supported.
fn admins_resolved_condition(
    wt: &WaddleTenant,
    server_tenants: &[WaddleTenant],
    scope: &ConditionScope<'_>,
) -> ConditionDraft {
    let hosted: BTreeSet<&str> = server_tenants
        .iter()
        .filter(|tenant| tenant.metadata.deletion_timestamp.is_none())
        .map(|tenant| tenant.spec.tenant_id.as_str())
        .collect();
    let unresolved = unresolved_admins(&wt.spec, &hosted);
    if unresolved.is_empty() {
        scope.cond(
            "AdminsResolved",
            "True",
            "Resolved",
            "Every spec.admins entry is an account of this tenant or of a tenant on the same server",
        )
    } else {
        scope.cond(
            "AdminsResolved",
            "False",
            "UnresolvedAdminHome",
            &format!(
                "spec.admins entries at a domain that is neither this tenant nor a WaddleTenant of server {} are inert: {}",
                wt.spec.server_ref.name,
                unresolved.join(", ")
            ),
        )
    }
}

/// `ExtensionPolicyEnforced` condition: the server projects but does not enforce the
/// extension policy yet, so a tenant that sets it says so. Quotas carry no condition: the
/// server enforces every `spec.quotas` limit (connections, rooms, storage, inference spend).
fn enforcement_conditions(wt: &WaddleTenant, scope: &ConditionScope<'_>) -> Vec<ConditionDraft> {
    let mut conditions = Vec::new();
    if wt.spec.extensions.is_some() {
        conditions.push(scope.cond(
            "ExtensionPolicyEnforced",
            "False",
            "NotEnforcedByServer",
            "spec.extensions is projected to the server, which does not enforce the tenant extension policy yet",
        ));
    }
    conditions
}

fn tombstone_refusal(tombstone: &TenantTombstone) -> (&'static str, String) {
    match tombstone.deletion_policy {
        TenantDeletionPolicy::Retain => (
            "RetainedDataExists",
            format!(
                "tenant {} was deleted at {} (WaddleTenant {}) and its data was retained{}; \
                 set annotation {ADOPT_RETAINED_DATA_ANNOTATION}: \"true\" to adopt it",
                tombstone.tenant_id,
                tombstone.deleted_at,
                tombstone.tenant_name,
                tombstone
                    .openfga_store_id
                    .as_deref()
                    .map(|id| format!(" (OpenFGA store {id})"))
                    .unwrap_or_default(),
            ),
        ),
        TenantDeletionPolicy::Purge => (
            "PurgePending",
            format!(
                "tenant {} was deleted with deletionPolicy Purge at {} and the server has a pending \
                 purge request; once the server has purged its data, set annotation \
                 {CONFIRM_PURGED_ANNOTATION}: \"{}\" to reuse the tenantId",
                tombstone.tenant_id, tombstone.deleted_at, tombstone.tenant_uid,
            ),
        ),
    }
}

/// Deletes the tenant's projection and rebuilds `<server>-tenants` without it.
async fn withdraw_projection(
    ctx: &TenantControllerContext,
    ns: &str,
    wt: &WaddleTenant,
    ws: &WaddleServer,
) -> Result<(), OperatorError> {
    withdraw_projection_config_map(&ctx.client, ns, wt, &ctx.leadership).await?;
    sync_server_tenants_config_map(
        &ctx.client,
        ns,
        &wt.spec.server_ref.name,
        Some(ws),
        &ctx.leadership,
    )
    .await
}

/// Patches a `Degraded` status (`Ready=False` with `reason`/`message` first, then
/// `conditions`) and emits a Warning event.
async fn report_degraded(
    ctx: &TenantControllerContext,
    wt: &WaddleTenant,
    scope: &ConditionScope<'_>,
    fields: TenantStatusFields,
    reason: &str,
    message: &str,
    conditions: Vec<ConditionDraft>,
) -> Result<Action, OperatorError> {
    let mut all = vec![scope.cond("Ready", "False", reason, message)];
    all.extend(conditions);
    let status = build_tenant_status(WaddleTenantPhase::Degraded, scope.generation, fields, all)?;
    publish_status(ctx, wt, &status).await?;
    publish_tenant_event(
        ctx.recorder.as_ref(),
        wt,
        EventType::Warning,
        reason,
        message,
    )
    .await;
    Ok(Action::requeue(Duration::from_secs(DEGRADED_REQUEUE_SECS)))
}

async fn handle_tenant_deletion(
    wt: &WaddleTenant,
    cr_name: &str,
    ns: &str,
    scope: &ConditionScope<'_>,
    ctx: &TenantControllerContext,
) -> Result<Action, OperatorError> {
    let policy = wt.spec.deletion_policy;
    let term_status = build_tenant_status(
        WaddleTenantPhase::Terminating,
        scope.generation,
        TenantStatusFields::carried(scope.existing),
        vec![scope.cond(
            "Ready",
            "False",
            "Terminating",
            &format!(
                "WaddleTenant is terminating (deletionPolicy {policy:?}) and cleaning up ingress and projection resources"
            ),
        )],
    )?;
    publish_status(ctx, wt, &term_status).await?;

    let server_name = wt.spec.server_ref.name.as_str();
    let server_api: Api<WaddleServer> = Api::namespaced(ctx.client.clone(), ns);
    let ws = server_api
        .get_opt(server_name)
        .await
        .map_err(|source| OperatorError::Kube {
            context: "get referenced WaddleServer during tenant deletion",
            source,
        })?;
    cleanup_tenant_ingress(&ctx.client, ns, cr_name, wt, ws.as_ref(), &ctx.leadership).await?;

    // Only a tenant that held its tenantId (published a projection or owns a store)
    // leaves a tombstone; a tenant that was never admitted has no data to retain.
    let snapshot = ServerTenantSnapshot::load(&ctx.client, ns, server_name).await?;
    let ids = OpenFgaIds::from_status(scope.existing);
    let held = snapshot.projection_of(wt).is_some() || ids.store_id.is_some();
    if held {
        let mut store_deleted = false;
        if policy == TenantDeletionPolicy::Purge {
            // A purge that cannot reach OpenFGA must not hold the finalizer forever: the
            // tombstone records that the store is still there, and adoption removes it.
            store_deleted = match purge_openfga_store(ctx, ws.as_ref(), ns, wt, &snapshot, &ids)
                .await
            {
                Ok(deleted) => deleted,
                Err(OperatorError::LeadershipLost) => return Err(OperatorError::LeadershipLost),
                Err(err) => {
                    publish_tenant_event(
                        ctx.recorder.as_ref(),
                        wt,
                        EventType::Warning,
                        "OpenFgaPurgeFailed",
                        &format!(
                            "Could not delete the OpenFGA store of tenant {}: {err}; it is recorded in the tombstone and removed when the tenantId is reused",
                            wt.spec.tenant_id
                        ),
                    )
                    .await;
                    false
                }
            };
        }
        let tombstone = TenantTombstone {
            tenant_id: wt.spec.tenant_id.clone(),
            server_name: server_name.to_owned(),
            tenant_name: cr_name.to_owned(),
            tenant_uid: wt.metadata.uid.clone().unwrap_or_default(),
            deletion_policy: policy,
            deleted_at: wt
                .metadata
                .deletion_timestamp
                .as_ref()
                .map_or_else(|| scope.now.to_owned(), |t| t.0.to_string()),
            openfga_store_id: ids.store_id.clone(),
            openfga_store_deleted: store_deleted,
        };
        record_tombstone(&ctx.client, ns, &tombstone, &ctx.leadership).await?;
    }

    delete_projection_config_map(&ctx.client, ns, wt, &ctx.leadership).await?;
    sync_server_tenants_config_map(&ctx.client, ns, server_name, ws.as_ref(), &ctx.leadership)
        .await?;

    remove_tenant_finalizer(&ctx.client, wt, &ctx.leadership).await?;
    ctx.metrics.remove_tenant(ns, cr_name);
    Ok(Action::await_change())
}

/// Deletes the tenant's OpenFGA store for `Purge`, unless another tenant still uses it.
/// Returns whether the store is gone.
async fn purge_openfga_store(
    ctx: &TenantControllerContext,
    ws: Option<&WaddleServer>,
    ns: &str,
    wt: &WaddleTenant,
    snapshot: &ServerTenantSnapshot,
    ids: &OpenFgaIds,
) -> Result<bool, OperatorError> {
    let Some(store_id) = ids.store_id.as_deref() else {
        return Ok(false);
    };
    let Some(ws) = ws.filter(|ws| ws.spec.authz.backend == AuthzBackendKind::OpenFga) else {
        tracing::warn!(
            tenant = %wt.spec.tenant_id,
            store_id,
            "cannot purge OpenFGA store: the WaddleServer is gone or no longer uses OpenFGA"
        );
        return Ok(false);
    };
    let shared = snapshot
        .tenants
        .iter()
        .chain(&snapshot.other_servers)
        .any(|other| {
            other.metadata.uid != wt.metadata.uid
                && other
                    .status
                    .as_ref()
                    .and_then(|s| s.openfga_store_id.as_deref())
                    == Some(store_id)
        });
    if shared {
        tracing::warn!(
            tenant = %wt.spec.tenant_id,
            store_id,
            "not purging OpenFGA store: another WaddleTenant records the same store"
        );
        return Ok(false);
    }
    openfga_client_for(ctx, ws, ns)
        .await?
        .delete_store(store_id)
        .await?;
    publish_tenant_event(
        ctx.recorder.as_ref(),
        wt,
        EventType::Normal,
        "OpenFgaStorePurged",
        &format!(
            "Deleted OpenFGA store {store_id} of tenant {}",
            wt.spec.tenant_id
        ),
    )
    .await;
    Ok(true)
}

async fn set_pending_status(
    wt: &WaddleTenant,
    scope: &ConditionScope<'_>,
    reason: &str,
    message: &str,
    ctx: &TenantControllerContext,
) -> Result<Action, OperatorError> {
    let status = build_tenant_status(
        WaddleTenantPhase::Pending,
        scope.generation,
        TenantStatusFields::carried(scope.existing),
        vec![
            scope.cond("Ready", "False", reason, message),
            scope.spec_valid(),
            scope.cond("ServerReady", "False", reason, message),
        ],
    )?;
    publish_status(ctx, wt, &status).await?;
    Ok(Action::requeue(Duration::from_secs(PENDING_REQUEUE_SECS)))
}

async fn openfga_client_for(
    ctx: &TenantControllerContext,
    ws: &WaddleServer,
    ns: &str,
) -> Result<OpenFgaClient, OperatorError> {
    let openfga = ws.spec.authz.openfga.as_ref().ok_or_else(|| {
        OperatorError::InvalidClusterState(
            "WaddleServer authz.backend is OpenFga without spec.authz.openfga".to_owned(),
        )
    })?;

    let endpoint = ctx.openfga_endpoint_override.clone().unwrap_or_else(|| {
        format!(
            "{}://{}.{}.svc:{}",
            openfga.scheme, openfga.service_name, ns, openfga.port
        )
    });

    let bearer_token = if let Some(sec_ref) = &openfga.auth_secret_ref {
        Some(read_secret_key_utf8(&ctx.client, ns, &sec_ref.name, &sec_ref.key).await?)
    } else {
        None
    };

    OpenFgaClient::new(endpoint, bearer_token)
}

/// Ensures the tenant's OpenFGA store exists and its latest authorization model is the
/// canonical one. Skips all OpenFGA calls while the recorded model hash matches.
async fn provision_tenant_openfga(
    ctx: &TenantControllerContext,
    ws: &WaddleServer,
    ns: &str,
    tenant_id: &str,
    ids: &mut OpenFgaIds,
) -> Result<(), OperatorError> {
    let desired = waddle_authorization_model()?;
    let desired_hash = authorization_model_hash(&desired);
    if ids.store_id.is_some()
        && ids.model_id.is_some()
        && ids.model_hash.as_deref() == Some(desired_hash.as_str())
    {
        return Ok(());
    }

    let fga_client = openfga_client_for(ctx, ws, ns).await?;
    let store_id = match ids.store_id.clone() {
        Some(id) => id,
        None => {
            let id = fga_client
                .ensure_store(&format!("waddle-tenant-{tenant_id}"))
                .await?;
            ids.store_id = Some(id.clone());
            id
        }
    };
    let model_id = fga_client
        .ensure_authorization_model(&store_id, &desired)
        .await?;
    ids.model_id = Some(model_id);
    ids.model_hash = Some(desired_hash);
    Ok(())
}

async fn read_secret_key_utf8(
    client: &Client,
    ns: &str,
    secret_name: &str,
    key: &str,
) -> Result<String, OperatorError> {
    let secret = Api::<Secret>::namespaced(client.clone(), ns)
        .get_opt(secret_name)
        .await
        .map_err(|source| OperatorError::Kube {
            context: "get OpenFGA auth Secret for tenant provisioning",
            source,
        })?
        .ok_or_else(|| OperatorError::OpenFga {
            context: "load OpenFGA auth token",
            detail: format!("Secret {secret_name} not found in namespace {ns}"),
        })?;
    let bytes = secret
        .data
        .and_then(|mut data| data.remove(key))
        .map(|b| b.0)
        .filter(|raw| !raw.is_empty())
        .ok_or_else(|| OperatorError::OpenFga {
            context: "load OpenFGA auth token",
            detail: format!("Secret {secret_name} lacks non-empty key '{key}'"),
        })?;
    let token = String::from_utf8(bytes).map_err(|_| OperatorError::OpenFga {
        context: "load OpenFGA auth token",
        detail: format!("Secret {secret_name}/{key} is not valid UTF-8"),
    })?;
    let trimmed = token.trim().to_owned();
    if trimmed.is_empty() {
        return Err(OperatorError::OpenFga {
            context: "load OpenFGA auth token",
            detail: format!("Secret {secret_name}/{key} is blank"),
        });
    }
    Ok(trimmed)
}

async fn ensure_tenant_finalizer(
    client: &Client,
    wt: &WaddleTenant,
    leadership: &LeadershipFence,
) -> Result<(), OperatorError> {
    let mut finalizers = wt.metadata.finalizers.clone().unwrap_or_default();
    if finalizers.iter().any(|f| f == TENANT_FINALIZER) {
        return Ok(());
    }
    finalizers.push(TENANT_FINALIZER.to_owned());

    let name = resources::tenant_name(wt)?;
    let ns = resources::tenant_namespace(wt)?;
    leadership.ensure_valid()?;

    let api: Api<WaddleTenant> = Api::namespaced(client.clone(), ns);
    let patch = json!({ "metadata": { "finalizers": finalizers } });
    api.patch(name, &PatchParams::default(), &Patch::Merge(&patch))
        .await
        .map_err(|source| OperatorError::Kube {
            context: "add finalizer to WaddleTenant",
            source,
        })?;
    Ok(())
}

async fn remove_tenant_finalizer(
    client: &Client,
    wt: &WaddleTenant,
    leadership: &LeadershipFence,
) -> Result<(), OperatorError> {
    let finalizers = wt.metadata.finalizers.clone().unwrap_or_default();
    if !finalizers.iter().any(|f| f == TENANT_FINALIZER) {
        return Ok(());
    }
    let remaining: Vec<String> = finalizers
        .into_iter()
        .filter(|f| f != TENANT_FINALIZER)
        .collect();

    let name = resources::tenant_name(wt)?;
    let ns = resources::tenant_namespace(wt)?;
    leadership.ensure_valid()?;

    let api: Api<WaddleTenant> = Api::namespaced(client.clone(), ns);
    let patch = json!({ "metadata": { "finalizers": remaining } });
    api.patch(name, &PatchParams::default(), &Patch::Merge(&patch))
        .await
        .map_err(|source| OperatorError::Kube {
            context: "remove finalizer from WaddleTenant",
            source,
        })?;
    Ok(())
}

/// Records the tenant's phase metric and patches its status when it changed.
async fn publish_status(
    ctx: &TenantControllerContext,
    wt: &WaddleTenant,
    desired: &WaddleTenantStatus,
) -> Result<bool, OperatorError> {
    let name = resources::tenant_name(wt)?;
    let ns = resources::tenant_namespace(wt)?;
    ctx.metrics
        .record_tenant_phase(ns, name, &wt.spec.tenant_id, desired.phase);
    patch_tenant_status_if_changed(&ctx.client, wt, desired, &ctx.leadership).await
}

async fn patch_tenant_status_if_changed(
    client: &Client,
    wt: &WaddleTenant,
    desired: &WaddleTenantStatus,
    leadership: &LeadershipFence,
) -> Result<bool, OperatorError> {
    if wt.status.as_ref() == Some(desired) {
        return Ok(false);
    }

    let name = resources::tenant_name(wt)?;
    let ns = resources::tenant_namespace(wt)?;
    leadership.ensure_valid()?;

    let api: Api<WaddleTenant> = Api::namespaced(client.clone(), ns);
    let payload = json!({
        "apiVersion": WaddleTenant::api_version(&()),
        "kind": WaddleTenant::kind(&()),
        "status": desired,
    });
    let params = PatchParams::apply(FIELD_MANAGER_TENANT_STATUS).force();
    api.patch_status(name, &params, &Patch::Apply(&payload))
        .await
        .map_err(|source| OperatorError::Kube {
            context: "patch WaddleTenant status",
            source,
        })?;
    Ok(true)
}

struct ConditionDraft {
    kind: &'static str,
    status: &'static str,
    reason: String,
    message: String,
    observed_generation: i64,
    last_transition_time: String,
}

fn make_condition(
    kind: &'static str,
    status: &'static str,
    reason: &str,
    message: &str,
    observed_generation: i64,
    now_rfc3339: &str,
    existing: Option<&WaddleTenantStatus>,
) -> ConditionDraft {
    let last_transition_time = existing
        .and_then(|s| {
            s.conditions
                .iter()
                .find(|c| c.type_ == kind && c.status == status)
        })
        .map_or_else(
            || now_rfc3339.to_owned(),
            |c| {
                chrono::DateTime::<chrono::Utc>::from_str(&c.last_transition_time.0.to_string())
                    .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
                    .unwrap_or_else(|_| c.last_transition_time.0.to_string())
            },
        );
    ConditionDraft {
        kind,
        status,
        reason: reason.to_owned(),
        message: message.to_owned(),
        observed_generation,
        last_transition_time,
    }
}

fn build_tenant_status(
    phase: WaddleTenantPhase,
    observed_generation: i64,
    fields: TenantStatusFields,
    drafts: Vec<ConditionDraft>,
) -> Result<WaddleTenantStatus, OperatorError> {
    let conditions = drafts
        .into_iter()
        .map(|draft| {
            let ts = k8s_openapi::jiff::Timestamp::from_str(&draft.last_transition_time).map_err(
                |err| {
                    OperatorError::InvalidClusterState(format!(
                        "invalid tenant condition timestamp '{}': {err}",
                        draft.last_transition_time
                    ))
                },
            )?;
            Ok(KubeCondition {
                type_: draft.kind.to_owned(),
                status: draft.status.to_owned(),
                reason: draft.reason,
                message: draft.message,
                observed_generation: Some(draft.observed_generation),
                last_transition_time: Time(ts),
            })
        })
        .collect::<Result<Vec<_>, OperatorError>>()?;

    Ok(WaddleTenantStatus {
        phase,
        observed_generation: Some(observed_generation),
        openfga_store_id: fields.openfga.store_id,
        openfga_model_id: fields.openfga.model_id,
        openfga_model_hash: fields.openfga.model_hash,
        lease_epoch: fields.lease_epoch,
        hostnames: fields.hostnames,
        dns_records: fields.dns_records,
        auth_redirect_uris: fields.auth_redirect_uris,
        sfu_companions: fields.sfu_companions,
        conditions,
    })
}

async fn publish_tenant_event(
    recorder: Option<&Recorder>,
    wt: &WaddleTenant,
    event_type: EventType,
    reason: &str,
    message: &str,
) {
    let Some(rec) = recorder else {
        return;
    };
    let ev = Event {
        type_: event_type,
        reason: reason.to_owned(),
        note: Some(message.chars().take(1000).collect()),
        action: "Reconcile".to_owned(),
        secondary: None,
    };
    let obj_ref = wt.object_ref(&());
    if let Err(err) = rec.publish(&ev, &obj_ref).await {
        tracing::warn!(
            error = %err,
            reason,
            "failed to publish Kubernetes Event for WaddleTenant"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tenant(spec_extra: serde_json::Value) -> WaddleTenant {
        let mut spec = serde_json::json!({
            "serverRef": { "name": "waddle" },
            "tenantId": "waddle.social",
            "admins": ["rawkode@waddle.social"],
        });
        spec.as_object_mut()
            .expect("spec object")
            .extend(spec_extra.as_object().expect("extra object").clone());
        let spec = serde_json::from_value(spec).expect("tenant spec");
        WaddleTenant::new("waddle-social", spec)
    }

    fn enforcement_types(wt: &WaddleTenant) -> Vec<&'static str> {
        let scope = ConditionScope {
            generation: 1,
            now: "2026-01-01T00:00:00Z",
            existing: None,
        };
        enforcement_conditions(wt, &scope)
            .into_iter()
            .map(|condition| condition.kind)
            .collect()
    }

    #[test]
    fn quotas_never_report_non_enforcement() {
        let quotas = tenant(serde_json::json!({
            "quotas": {
                "maxConcurrentConnections": 1000,
                "maxRooms": 200,
                "maxStorageBytes": 1_073_741_824u64,
                "maxInferenceSpendMicrocents": 50_000_000u64
            }
        }));
        assert_eq!(enforcement_types(&quotas), Vec::<&str>::new());
    }

    #[test]
    fn extension_policy_still_reports_non_enforcement() {
        let both = tenant(serde_json::json!({
            "quotas": { "maxRooms": 1 },
            "extensions": { "enabledPlugins": ["ai"] }
        }));
        assert_eq!(enforcement_types(&both), vec!["ExtensionPolicyEnforced"]);
    }

    #[test]
    fn companion_results_are_projected_without_changing_tenant_phase() {
        let snapshot = json!({
            "sfu": "shared",
            "version": {"state": "missing", "reason": "Not exposed"},
            "recorder": {"state": "failing", "reason": "Timeout"},
            "captions": {"state": "ready", "reason": "Answered"}
        });
        let mut fields = TenantStatusFields::default();
        tenant_serving::CompanionObservation::Reported(Some(
            serde_json::from_value(snapshot.clone()).expect("companion results"),
        ))
        .update(&mut fields.sfu_companions);

        let status = build_tenant_status(WaddleTenantPhase::Ready, 1, fields, Vec::new())
            .expect("tenant status");
        assert_eq!(status.phase, WaddleTenantPhase::Ready);
        assert_eq!(
            serde_json::to_value(&status).expect("status JSON")["sfuCompanions"],
            snapshot
        );

        let mut fields = TenantStatusFields::carried(Some(&status));
        tenant_serving::CompanionObservation::Unreported.update(&mut fields.sfu_companions);
        assert_eq!(fields.sfu_companions, status.sfu_companions);
        tenant_serving::CompanionObservation::Reported(None).update(&mut fields.sfu_companions);
        let cleared = build_tenant_status(WaddleTenantPhase::Ready, 1, fields, Vec::new())
            .expect("tenant status");
        assert_eq!(cleared.phase, WaddleTenantPhase::Ready);
        assert!(serde_json::to_value(&cleared)
            .expect("status JSON")
            .get("sfuCompanions")
            .is_none());
    }

    #[test]
    fn admins_resolve_against_the_tenants_of_the_same_server() {
        let scope = ConditionScope {
            generation: 1,
            now: "2026-01-01T00:00:00Z",
            existing: None,
        };
        let waddle = tenant(serde_json::json!({
            "admins": ["rawkode@waddle.social", "david@rawkode.academy"]
        }));
        let sibling = |tenant_id: &str| {
            let mut sibling = tenant(serde_json::json!({}));
            sibling.spec.tenant_id = tenant_id.to_owned();
            sibling
        };

        let resolved = admins_resolved_condition(
            &waddle,
            &[waddle.clone(), sibling("rawkode.academy")],
            &scope,
        );
        assert_eq!((resolved.kind, resolved.status), ("AdminsResolved", "True"));

        let unresolved = admins_resolved_condition(&waddle, std::slice::from_ref(&waddle), &scope);
        assert_eq!(unresolved.status, "False");
        assert_eq!(unresolved.reason, "UnresolvedAdminHome");
        assert!(unresolved.message.contains("david@rawkode.academy"));
        assert!(!unresolved.message.contains("rawkode@waddle.social,"));

        // A sibling that is being deleted no longer hosts its admins.
        let mut terminating = sibling("rawkode.academy");
        terminating.metadata.deletion_timestamp =
            Some(Time(k8s_openapi::jiff::Timestamp::UNIX_EPOCH));
        let gone = admins_resolved_condition(&waddle, &[waddle.clone(), terminating], &scope);
        assert_eq!(gone.reason, "UnresolvedAdminHome");
    }
}
