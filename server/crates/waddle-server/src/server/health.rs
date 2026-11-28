use crate::clustering::NodeAdmissionError;
use crate::clustering::NodeLifecycle;
use crate::db::lineage::{LineageReport, LineageStatus};
use crate::db::PoolHealth;
use crate::server::liveness::{RuntimeProgress, RUNTIME_PROGRESS_STALL_LIMIT};
use crate::server::tenant_routing::TenantHostResolver;
use crate::server::AppState;
use axum::extract::State;
use axum::http::{header, HeaderName, Method, StatusCode};
use axum::response::{IntoResponse, Json};
use serde::Serialize;
use serde_json::json;
use std::sync::Arc;
use tower_http::cors::CorsLayer;
use tracing::{info, warn};

const LINEAGE_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1500);
/// Per-boundary probe budget, deliberately inside the joint deadline so a
/// single slow pool reports as that store's typed `probe_timeout` (and the
/// sticky path can keep proven boundaries) rather than the whole request
/// hitting the outer deadline.
const LINEAGE_PER_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1200);

/// Configure the CORS layer.
///
/// Multi-tenant mode (`WADDLE_TENANTS_DIR`): a cross-origin request is allowed
/// only when the tenant its `Host` resolves to trusts the request's `Origin`
/// — the tenant's own hosts and its manifest `corsOrigins`
/// ([`crate::server::tenant_routing::ResolvedTenant::trusted_origins`]). One
/// tenant's web origins are never trusted on another tenant's hosts,
/// `WADDLE_CORS_ORIGINS` is ignored, and CORS is never permissive.
///
/// Single-tenant mode: the origins in `WADDLE_CORS_ORIGINS` (comma-separated)
/// and the server's own origin are allowed; with `WADDLE_CORS_ORIGINS` unset
/// CORS is permissive (development).
pub(crate) fn configure_cors_with_resolver(tenant_resolver: Arc<TenantHostResolver>) -> CorsLayer {
    let origins = std::env::var("WADDLE_CORS_ORIGINS").ok();
    cors_layer(origins.as_deref(), tenant_resolver)
}

/// [`configure_cors_with_resolver`] with an explicit `WADDLE_CORS_ORIGINS`
/// value.
pub(crate) fn cors_layer(
    origins: Option<&str>,
    tenant_resolver: Arc<TenantHostResolver>,
) -> CorsLayer {
    build_cors_with_resolver(origins, Some(tenant_resolver))
}

#[cfg(test)]
pub(crate) fn build_cors(origins: Option<&str>) -> CorsLayer {
    build_cors_with_resolver(origins, None)
}

fn build_cors_with_resolver(
    origins: Option<&str>,
    tenant_resolver: Option<Arc<TenantHostResolver>>,
) -> CorsLayer {
    use axum::http::HeaderValue;
    use tower_http::cors::AllowOrigin;

    let origins = origins.filter(|origins| !origins.trim().is_empty());
    if let Some(resolver) = tenant_resolver
        .as_ref()
        .filter(|resolver| resolver.is_multi_tenant())
    {
        if origins.is_some() {
            warn!(
                "WADDLE_CORS_ORIGINS is ignored in multi-tenant mode; list each tenant's web origins in its manifest corsOrigins"
            );
        }
        info!("Configured per-tenant CORS from tenant manifests");
        let resolver = Arc::clone(resolver);
        return strict_cors(AllowOrigin::predicate(
            move |origin: &HeaderValue, parts| {
                resolver.request_trusts_origin(&parts.headers, &parts.uri, origin)
            },
        ));
    }

    let Some(origins) = origins else {
        return CorsLayer::permissive();
    };
    let allowed: Vec<HeaderValue> = origins
        .split(',')
        .filter_map(|o| o.trim().parse().ok())
        .collect();
    if allowed.is_empty() && tenant_resolver.is_none() {
        warn!(
            "WADDLE_CORS_ORIGINS set but no valid origins parsed, falling back to permissive CORS"
        );
        return CorsLayer::permissive();
    }
    info!(origins = ?allowed, "Configured CORS with explicit allowed origins");
    let allow_origin = if let Some(resolver) = tenant_resolver {
        let allowed = Arc::new(allowed);
        AllowOrigin::predicate(move |origin: &HeaderValue, parts| {
            allowed.iter().any(|entry| entry == origin)
                || resolver.request_trusts_origin(&parts.headers, &parts.uri, origin)
        })
    } else {
        AllowOrigin::list(allowed)
    };
    strict_cors(allow_origin)
}

fn strict_cors(allow_origin: tower_http::cors::AllowOrigin) -> CorsLayer {
    CorsLayer::new()
        .allow_origin(allow_origin)
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers([
            header::ACCEPT,
            header::AUTHORIZATION,
            header::CONTENT_TYPE,
            header::ORIGIN,
            // W3C Trace Context — browsers won't send these
            // cross-origin unless explicitly allowed, which
            // would silently break end-to-end traces from
            // the chat frontend into the server.
            HeaderName::from_static("traceparent"),
            HeaderName::from_static("tracestate"),
            HeaderName::from_static("baggage"),
            HeaderName::from_static("x-waddle-session-id"),
        ])
        .allow_credentials(true)
}

/// Response for detailed health check
#[derive(Debug, Serialize)]
struct DetailedHealthResponse {
    status: String,
    service: String,
    version: String,
    license: String,
    database: DatabaseHealthStatus,
}

#[derive(Debug, Serialize)]
struct DatabaseHealthStatus {
    status: String,
    global_healthy: bool,
    waddle_dbs_healthy: bool,
    loaded_waddle_count: usize,
}

impl From<PoolHealth> for DatabaseHealthStatus {
    fn from(health: PoolHealth) -> Self {
        Self {
            status: if health.is_healthy() {
                "healthy"
            } else {
                "unhealthy"
            }
            .to_string(),
            global_healthy: health.global_healthy,
            waddle_dbs_healthy: health.waddle_dbs_healthy,
            loaded_waddle_count: health.loaded_waddle_count,
        }
    }
}

/// Liveness endpoint (`/health`, `/healthz`).
///
/// Answers one question: can this process still recover by itself? It never
/// touches a database, lineage or claims — a Postgres outage must take pods
/// out of the endpoint set via `/ready` while they stay live; failing
/// liveness on it would restart every replica at once and reconnect every
/// client. It fails only for states a restart is the remedy for:
/// - the runtime-progress heartbeat (`crate::server::liveness`) has stalled;
/// - the node took a clustering fatal fence and its node-lease loop finished
///   the terminal demotion ([`NodeLifecycle::is_terminally_fenced`]): it
///   stays `FencedRecovering` with no re-registration loop left, so only a
///   new incarnation can serve;
/// - the clustering scope stopped while the process keeps running and the
///   node-lease loop has exited
///   ([`NodeLifecycle::is_clustering_stopped_while_process_runs`]), e.g. after
///   the swarm's keypair-slot lease self-fenced during a Postgres outage
///   longer than its TTL: the same unrecoverable state, reached without a
///   fatal fence.
pub(crate) async fn health_handler(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    liveness_response(&state.runtime_progress, &state.node_lifecycle)
}

/// Why liveness fails. Rendered as the `error` field at the HTTP boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LivenessFailure {
    TerminallyFenced,
    /// Distinct from `TerminallyFenced` so operators can tell a fatal fence
    /// from a clustering-scope stop (no fatal fence, e.g. keypair-slot lease
    /// loss); both mean only a restart recovers the node.
    ClusteringStopped,
    RuntimeStalled {
        stalled_ms: u64,
    },
}

impl LivenessFailure {
    fn as_str(self) -> &'static str {
        match self {
            Self::TerminallyFenced => "terminally_fenced",
            Self::ClusteringStopped => "clustering_stopped",
            Self::RuntimeStalled { .. } => "runtime_stalled",
        }
    }
}

fn liveness_failure(
    progress: &RuntimeProgress,
    lifecycle: &NodeLifecycle,
) -> Option<LivenessFailure> {
    if lifecycle.is_terminally_fenced() {
        return Some(LivenessFailure::TerminallyFenced);
    }
    if lifecycle.is_clustering_stopped_while_process_runs() {
        return Some(LivenessFailure::ClusteringStopped);
    }
    let stalled_for = progress.stalled_for();
    (stalled_for > RUNTIME_PROGRESS_STALL_LIMIT).then(|| LivenessFailure::RuntimeStalled {
        stalled_ms: u64::try_from(stalled_for.as_millis()).unwrap_or(u64::MAX),
    })
}

fn liveness_response(
    progress: &RuntimeProgress,
    lifecycle: &NodeLifecycle,
) -> (StatusCode, Json<serde_json::Value>) {
    let Some(failure) = liveness_failure(progress, lifecycle) else {
        return (
            StatusCode::OK,
            Json(json!({
                "status": "healthy",
                "service": "waddle-server",
                "version": env!("CARGO_PKG_VERSION"),
                "license": env!("CARGO_PKG_LICENSE")
            })),
        );
    };
    warn!(?failure, "Liveness check failed");
    let mut body = json!({
        "status": "unhealthy",
        "service": "waddle-server",
        "version": env!("CARGO_PKG_VERSION"),
        "error": failure.as_str()
    });
    if let LivenessFailure::RuntimeStalled { stalled_ms } = failure {
        body["stalled_ms"] = json!(stalled_ms);
    }
    (StatusCode::SERVICE_UNAVAILABLE, Json(body))
}

async fn health_for_serving_generation<T>(
    lifecycle: &NodeLifecycle,
    health_check: impl std::future::Future<Output = T>,
) -> Result<T, NodeAdmissionError> {
    let permit = lifecycle.admit()?;
    let health = health_check.await;
    permit.revalidate()?;
    Ok(health)
}

/// A node held out of `Serving` — including one held there by a failed
/// startup lineage attestation — must still tell the operator *why*: the
/// lifecycle admission state alone reads as a generic "Starting", so the
/// live per-store lineage statuses are attached whenever they are not clean.
fn lifecycle_not_ready_response(
    lifecycle: &NodeLifecycle,
    error: &NodeAdmissionError,
    lineage: Result<LineageReport, LineageStatus>,
) -> (StatusCode, Json<serde_json::Value>) {
    let admission = lifecycle.admission();
    warn!(?admission, %error, "Readiness check: node is not admitting clients");
    let lineage_value = lineage_json(lineage);
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({
            "status": "not_ready",
            "service": "waddle-server",
            "version": env!("CARGO_PKG_VERSION"),
            "admission": format!("{admission:?}"),
            "lineage": lineage_value
        })),
    )
}

/// Readiness check endpoint (for orchestrators).
///
/// Readiness owns every dependency check — liveness (`/health`) reports
/// process progress only. It validates DB pool health, per-store lineage
/// **and** the ADR-0017 Phase 3 Slice 2 clustering readiness signal, all
/// inside `LINEAGE_PROBE_TIMEOUT` so an unreachable database answers `503`
/// before the kubelet's 2 s probe timeout: a node
/// that has self-fenced its entity-ownership claims (node-lease heartbeat
/// lost, or Postgres unreachable past the lease deadline) must not stay in
/// the client Service/Ingress endpoint set — clients whose sockets it just
/// closed would otherwise be routed straight back to the still-refusing
/// node. The same lifecycle also fails closed when a critical local actor
/// terminates in a single-node deployment.
pub(crate) async fn readiness_handler(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    // One deadline bounds the WHOLE readiness body — pool health and lineage
    // probes run concurrently inside it — so a stalled pool acquisition
    // cannot eat the kubelet's 2s budget and surface as an untyped
    // client-side probe timeout.
    let readiness = async {
        tokio::time::timeout(LINEAGE_PROBE_TIMEOUT, async {
            tokio::join!(state.db_pool.health_check(), lineage_readiness(&state))
        })
        .await
    };
    match health_for_serving_generation(&state.node_lifecycle, readiness).await {
        Err(error) => {
            // A not-Serving node reports the stored LATCHING report (live
            // drift or startup-definitive failure) when one exists, else the
            // startup attestation outcome: free, cannot double the request's
            // deadline, and names the failure that actually took the node
            // down.
            let lineage = state
                .lineage_latched
                .get()
                .or_else(|| state.lineage_startup.get())
                .cloned()
                .ok_or(LineageStatus::Initializing);
            lifecycle_not_ready_response(&state.node_lifecycle, &error, lineage)
        }
        Ok(Err(_)) => {
            warn!("Readiness check: deadline exceeded before health/lineage completed");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({
                    "status": "not_ready",
                    "service": "waddle-server",
                    "version": env!("CARGO_PKG_VERSION"),
                    "database": { "status": "timeout" },
                    "lineage": { "status": LineageStatus::ProbeTimeout.as_str() }
                })),
            )
        }
        Ok(Ok((Ok(health), Ok(report)))) if health.is_healthy() && report.is_attested() => {
            attested_readiness_response(state.host_grant_gate.get().map(Arc::as_ref))
        }
        Ok(Ok((Ok(health), Ok(report)))) if health.is_healthy() => {
            lineage_not_ready_response(report)
        }
        Ok(Ok((Ok(_), Err(status)))) => lineage_status_response(status),
        Ok(Ok((Ok(health), lineage))) => {
            warn!(
                global_healthy = health.global_healthy,
                waddle_dbs_healthy = health.waddle_dbs_healthy,
                loaded_waddle_count = health.loaded_waddle_count,
                "Readiness check: database pool not fully ready"
            );
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({
                    "status": "not_ready",
                    "service": "waddle-server",
                    "version": env!("CARGO_PKG_VERSION"),
                    "database": {
                        "status": "not_ready",
                        "global_healthy": health.global_healthy,
                        "waddle_dbs_healthy": health.waddle_dbs_healthy,
                        "loaded_waddle_count": health.loaded_waddle_count
                    },
                    "lineage": lineage_json(lineage)
                })),
            )
        }
        Ok(Ok((Err(e), lineage))) => {
            warn!(error = %e, "Readiness check failed");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({
                    "status": "not_ready",
                    "service": "waddle-server",
                    "version": env!("CARGO_PKG_VERSION"),
                    "database": {
                        "status": format!("error: {}", e)
                    },
                    "lineage": lineage_json(lineage)
                })),
            )
        }
    }
}

/// Readiness of a replica whose database is healthy and whose lineage is
/// attested, by what its host-grant gate says (see
/// `permissions::host_grant::runtime_attach`, "Readiness").
///
/// Only a configured restore epoch below the one the database records,
/// while an unretired scope is enrolled, takes the replica out of the
/// endpoint set: that configuration is this replica's alone and predates a
/// declared restore. Readiness never depends on SpiceDB or on a failure
/// every replica shares (a refused authority, a configuration ahead of the
/// owner phase, the runtime role's grants, verifications that cannot
/// complete): failing it would take every replica out of the endpoint set,
/// rooms no scope manages included, while managed rooms are refused either
/// way. The replica stays ready and names the failure; the gate logs and
/// counts it. A runtime role or network path wrong on this replica alone
/// keeps it ready as well, with the `waddle.host_grant.authority.unverified`
/// gauge as the signal. A deployment with no unretired scope reports
/// `unmanaged`.
pub(crate) fn attested_readiness_response(
    gate: Option<&crate::permissions::host_grant::HostGrantAttachmentGate>,
) -> (StatusCode, Json<serde_json::Value>) {
    use crate::permissions::host_grant::GateReadiness;
    let readiness = gate.map(|gate| gate.readiness());
    let ready = !matches!(readiness, Some(GateReadiness::NotReady(_)));
    let mut body = json!({
        "status": if ready { "ready" } else { "not_ready" },
        "service": "waddle-server",
        "version": env!("CARGO_PKG_VERSION"),
        "database": "ready",
        "lineage": "attested"
    });
    match readiness {
        None | Some(GateReadiness::Verified) => {}
        Some(readiness) => body["host_grants"] = json!(readiness.as_str()),
    }
    let status = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (status, Json(body))
}

async fn lineage_readiness(state: &AppState) -> Result<LineageReport, LineageStatus> {
    let Some(registry) = state.lineage_registry.get() else {
        return Err(LineageStatus::Initializing);
    };
    let report = registry
        .attest(
            &state.lineage_config,
            state.clustering_enabled,
            LINEAGE_PER_PROBE_TIMEOUT,
        )
        .await;
    // Live drift fails CLOSED, not just unready: a definitive lineage
    // failure appearing while this node is Serving (database restored or
    // replaced under the running process) latches the lifecycle — demoting
    // the node and revoking its serving generation so existing WebSocket
    // sessions and direct upgrades stop writing through the wrong database.
    // Transport-only failures never latch (sticky-success already absorbs
    // them on proven boundaries).
    // Keyed on "startup attested" rather than "currently Serving": a lease
    // self-fence can win the race mid-probe, and a definitive mismatch
    // observed on a fenced-recovering (or draining) node must still latch —
    // otherwise recovery would re-serve against the drifted database until
    // the next probe.
    if !report.is_attested()
        && !report.is_transient_only()
        && !state.node_lifecycle.startup_blocked()
        && state
            .lineage_startup
            .get()
            .is_some_and(LineageReport::is_attested)
    {
        for (store, status) in report.failures() {
            tracing::error!(
                store = %store,
                status = status.as_str(),
                "definitive lineage failure on a serving node; latching and revoking admission"
            );
        }
        let _ = state.lineage_latched.set(report.clone());
        state.node_lifecycle.latch_startup_block();
        // The latch cut client admission, but the janitor fleet (not all of
        // which consults the lifecycle) would keep mutating the replaced
        // database. A database swapped under a running node is a controlled
        // crash: give the 503 response and logs a moment to flush, then
        // exit — the next boot's pre-migration guard refuses the foreign
        // database with zero writes. Compiled out of unit-test builds
        // (which run the handler in-process); the spawned-binary
        // integration tests exercise the real exit.
        #[cfg(not(test))]
        tokio::spawn(async {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            tracing::error!(
                "exiting: definitive lineage drift detected on a serving node (see prior errors)"
            );
            std::process::exit(1);
        });
    }
    Ok(report)
}

fn lineage_json(lineage: Result<LineageReport, LineageStatus>) -> serde_json::Value {
    match lineage {
        Ok(report) if report.is_attested() => serde_json::Value::String("attested".to_string()),
        Ok(report) => serde_json::Value::Object(
            report
                .failures()
                .iter()
                .map(|(store, status)| {
                    (
                        store.to_string(),
                        serde_json::Value::String(status.as_str().to_string()),
                    )
                })
                .collect(),
        ),
        Err(status) => json!({ "status": status.as_str() }),
    }
}

fn lineage_not_ready_response(report: LineageReport) -> (StatusCode, Json<serde_json::Value>) {
    let statuses = report
        .failures()
        .iter()
        .map(|(store, status)| {
            (
                store.to_string(),
                serde_json::Value::String(status.as_str().to_string()),
            )
        })
        .collect::<serde_json::Map<_, _>>();
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({
            "status": "not_ready",
            "service": "waddle-server",
            "version": env!("CARGO_PKG_VERSION"),
            "lineage": statuses
        })),
    )
}

fn lineage_status_response(status: LineageStatus) -> (StatusCode, Json<serde_json::Value>) {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({
            "status": "not_ready",
            "service": "waddle-server",
            "version": env!("CARGO_PKG_VERSION"),
            "lineage": { "status": status.as_str() }
        })),
    )
}

/// Prometheus metrics endpoint.
pub(crate) async fn metrics_handler() -> impl IntoResponse {
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        waddle_xmpp::prometheus::render_metrics(),
    )
}

/// Detailed health check endpoint (for monitoring)
pub(crate) async fn detailed_health_handler(
    State(state): State<Arc<AppState>>,
) -> impl IntoResponse {
    match state.db_pool.health_check().await {
        Ok(health) => {
            let status = if health.is_healthy() {
                "healthy"
            } else {
                "degraded"
            };
            let status_code = if health.is_healthy() {
                StatusCode::OK
            } else {
                StatusCode::SERVICE_UNAVAILABLE
            };

            (
                status_code,
                Json(DetailedHealthResponse {
                    status: status.to_string(),
                    service: "waddle-server".to_string(),
                    version: env!("CARGO_PKG_VERSION").to_string(),
                    license: env!("CARGO_PKG_LICENSE").to_string(),
                    database: health.into(),
                }),
            )
        }
        Err(e) => {
            warn!("Detailed health check failed: {}", e);
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(DetailedHealthResponse {
                    status: "unhealthy".to_string(),
                    service: "waddle-server".to_string(),
                    version: env!("CARGO_PKG_VERSION").to_string(),
                    license: env!("CARGO_PKG_LICENSE").to_string(),
                    database: DatabaseHealthStatus {
                        status: format!("error: {}", e),
                        global_healthy: false,
                        waddle_dbs_healthy: false,
                        loaded_waddle_count: 0,
                    },
                }),
            )
        }
    }
}

#[cfg(test)]
mod readiness_generation_tests {
    use super::*;
    use async_trait::async_trait;
    use axum::body::Body;
    use axum::response::Response;
    use http_body_util::BodyExt;
    use kameo::actor::Spawn;
    use std::str::FromStr;
    use std::sync::Arc;

    use crate::config::LineageConfig;
    use crate::db::lineage::{
        enroll, ensure_table, AttestedLineage, DatabaseLineageAttestor, DeploymentUuid,
        DurableStore, LineageAttestor, LineageRegistryBuilder,
    };
    use crate::db::{Database, DatabaseConfig, DatabaseDriver, DatabasePool, PoolConfig};
    use crate::permissions::PermissionActor;
    use crate::server::{AppState, AppStateDeps};
    use waddle_xmpp::pubsub::InMemoryPubSubStorage;
    use waddle_xmpp::xep::xep0421::OccupantIdSecret;

    fn configured_lineage() -> LineageConfig {
        LineageConfig {
            deployment_uuid: Some(
                DeploymentUuid::from_str("018f47b2-4b2e-7a3a-9a4c-52a5a6a90001")
                    .expect("valid deployment UUID"),
            ),
            action: None,
        }
    }

    async fn response_json(response: Response<Body>) -> serde_json::Value {
        let body = response
            .into_body()
            .collect()
            .await
            .expect("response body")
            .to_bytes();
        serde_json::from_slice(&body).expect("response JSON")
    }

    async fn sqlite_pool(name: &str) -> Arc<DatabasePool> {
        let config = DatabaseConfig::new(
            DatabaseDriver::Sqlite,
            format!("sqlite:file:{name}?mode=memory&cache=shared"),
        );
        Arc::new(
            DatabasePool::try_new(config, PoolConfig)
                .await
                .expect("sqlite pool"),
        )
    }

    struct PostgresFixture {
        db: Database,
        admin: sqlx::PgPool,
        schema: String,
    }

    fn postgres_url_with_search_path(database_url: &str, schema: &str) -> String {
        let mut url = url::Url::parse(database_url).expect("parse postgres url");
        let retained: Vec<(String, String)> = url
            .query_pairs()
            .filter(|(key, _)| key != "options")
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect();
        url.query_pairs_mut()
            .clear()
            .extend_pairs(retained.iter().map(|(key, value)| (key, value)))
            .append_pair("options", &format!("-c search_path={schema}"));
        url.to_string()
    }

    async fn postgres_fixture(prefix: &str) -> Option<PostgresFixture> {
        let Some(database_url) = waddle_ws_test_support::require_test_postgres_url() else {
            eprintln!(
                "skipping: WADDLE_TEST_POSTGRES_URL not set \
                 (readiness PostgreSQL colocation test)"
            );
            return None;
        };
        let admin = sqlx::PgPool::connect(&database_url)
            .await
            .expect("connect postgres admin pool");
        let schema = format!(
            "waddle_test_readiness_{prefix}_{}",
            uuid::Uuid::new_v4().simple()
        );
        sqlx::query(&format!("CREATE SCHEMA {schema}"))
            .execute(&admin)
            .await
            .expect("create isolated postgres schema");
        let db = Database::from_config(
            "readiness-postgres-test",
            &DatabaseConfig::new(
                DatabaseDriver::Postgres,
                postgres_url_with_search_path(&database_url, &schema),
            ),
        )
        .await
        .expect("open isolated postgres database");
        Some(PostgresFixture { db, admin, schema })
    }

    async fn drop_postgres_fixture(fixture: PostgresFixture) {
        let PostgresFixture { db, admin, schema } = fixture;
        drop(db);
        sqlx::query(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
            .execute(&admin)
            .await
            .expect("drop isolated postgres schema");
    }

    fn test_state(db_pool: Arc<DatabasePool>, clustering_enabled: bool) -> AppState {
        use jid::{BareJid, DomainPart};

        let blob_storage = crate::storage::build_blob_storage()
            .unwrap_or_else(|error| panic!("failed to initialize blob storage: {error}"));
        let permission_actor = PermissionActor::spawn(PermissionActor::new_for_tests(Arc::new(
            db_pool.global().clone(),
        )));
        let muc_domain =
            DomainPart::from_str("muc.localhost").expect("test MUC domain parses as DomainPart");
        let occupant_id_secret =
            OccupantIdSecret::try_new(b"test-occupant-id-secret-32-bytes-long".to_vec())
                .expect("test occupant-id secret meets length floor");
        let room_registry = waddle_xmpp::muc::room_registry_actor::RoomRegistryActor::spawn(
            waddle_xmpp::muc::room_registry_actor::RoomRegistryActor::new(
                muc_domain.to_string(),
                occupant_id_secret.clone(),
            ),
        );
        let spaces_jid: BareJid = "spaces.localhost"
            .parse()
            .expect("test spaces JID parses as BareJid");

        AppState::new_with_deps(AppStateDeps {
            db_pool,
            blob_storage,
            inbox_storage: Arc::new(waddle_xmpp::inbox::storage::InMemoryInboxStorage::new()),
            spaces_metadata_store: Arc::new(
                crate::spaces_metadata::InMemorySpacesMetadataStore::new(),
            ),
            channel_space_link_store: Arc::new(
                crate::channel_space_links::InMemoryChannelSpaceLinkStore::new(),
            ),
            pubsub_storage: Arc::new(InMemoryPubSubStorage::new()),
            room_registry,
            spaces_jid,
            muc_domain,
            occupant_id_secret,
            permission_actor,
            server_owner_jids: Arc::from(Vec::new()),
            node_lifecycle: crate::clustering::NodeLifecycle::new(),
            max_websocket_connections: crate::config::MaxWebSocketConnections::default(),
            clustering_claims: crate::clustering::ClusteringHandles::default(),
            lineage_config: configured_lineage(),
            server_hats: waddle_xmpp::xep::xep0317::ServerHats::default(),
            clustering_enabled,
        })
    }

    struct GateAttestor {
        started_tx: tokio::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        release_rx: tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
        result: AttestedLineage,
    }

    impl GateAttestor {
        fn success(
            started_tx: tokio::sync::oneshot::Sender<()>,
            release_rx: tokio::sync::oneshot::Receiver<()>,
        ) -> Self {
            Self {
                started_tx: tokio::sync::Mutex::new(Some(started_tx)),
                release_rx: tokio::sync::Mutex::new(Some(release_rx)),
                result: AttestedLineage {
                    lineage_uuid: crate::db::lineage::LineageUuid::new(),
                    deployment_uuid: configured_lineage()
                        .deployment_uuid
                        .expect("configured deployment UUID"),
                    postgres_identity: None,
                },
            }
        }
    }

    #[async_trait]
    impl LineageAttestor for GateAttestor {
        async fn attest(
            &self,
            _config: &LineageConfig,
        ) -> Result<AttestedLineage, crate::db::DatabaseError> {
            if let Some(started_tx) = self.started_tx.lock().await.take() {
                let _ = started_tx.send(());
            }
            if let Some(release_rx) = self.release_rx.lock().await.take() {
                let _ = release_rx.await;
            }
            Ok(self.result.clone())
        }

        fn driver(&self) -> DatabaseDriver {
            DatabaseDriver::Sqlite
        }
    }

    async fn assert_transition_during_health_returns_unavailable(
        transition: impl FnOnce(&crate::clustering::NodeLifecycle),
    ) -> crate::clustering::NodeAdmissionError {
        let lifecycle = crate::clustering::NodeLifecycle::new();
        let worker_lifecycle = lifecycle.clone();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let worker = tokio::spawn(async move {
            health_for_serving_generation(&worker_lifecycle, async move {
                let _ = started_tx.send(());
                let _ = release_rx.await;
                true
            })
            .await
        });

        started_rx.await.expect("health check started");
        transition(&lifecycle);
        let _ = release_tx.send(());
        let error = worker
            .await
            .expect("health race task")
            .expect_err("changed serving generation must not become ready");

        assert_eq!(
            lifecycle_not_ready_response(&lifecycle, &error, Err(LineageStatus::Initializing))
                .into_response()
                .status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        error
    }

    #[tokio::test]
    async fn fence_during_database_health_cannot_return_ready() {
        let _ = assert_transition_during_health_returns_unavailable(|lifecycle| {
            lifecycle.begin_fenced_recovery();
        })
        .await;
    }

    #[tokio::test]
    async fn critical_failure_during_database_health_cannot_return_ready() {
        let _ = assert_transition_during_health_returns_unavailable(|lifecycle| {
            lifecycle.fail(crate::clustering::CriticalNodeFailure::RoomRegistryTerminated);
        })
        .await;
    }

    #[tokio::test]
    async fn fence_and_recovery_during_database_health_revokes_old_readiness_probe() {
        let error = assert_transition_during_health_returns_unavailable(|lifecycle| {
            lifecycle.begin_fenced_recovery();
            lifecycle.serve();
            assert_eq!(
                lifecycle.admission(),
                crate::clustering::NodeAdmission::Serving
            );
        })
        .await;
        assert_eq!(error, crate::clustering::NodeAdmissionError::Revoked);
    }

    #[tokio::test]
    async fn healthy_database_in_same_serving_generation_is_ready() {
        let lifecycle = crate::clustering::NodeLifecycle::new();
        assert!(health_for_serving_generation(&lifecycle, async { true })
            .await
            .expect("serving generation"));
    }

    #[tokio::test]
    async fn readiness_returns_initializing_before_lineage_registry_is_sealed() {
        let state = Arc::new(test_state(
            sqlite_pool("readiness-initializing").await,
            false,
        ));

        let response = readiness_handler(State(state)).await.into_response();
        let json = response_json(response).await;

        assert_eq!(json["status"], "not_ready");
        assert_eq!(json["lineage"]["status"], "initializing");
    }

    #[tokio::test]
    async fn readiness_returns_attested_when_database_and_lineage_are_ready() {
        let db = Database::in_memory("readiness-attested")
            .await
            .expect("open sqlite database");
        enroll(&db, &configured_lineage())
            .await
            .expect("enroll lineage");
        let pool = sqlite_pool("readiness-attested-global").await;
        let state = test_state(pool, false);
        let mut registry = LineageRegistryBuilder::default();
        registry.register_probe(
            DurableStore::Global,
            Arc::new(DatabaseLineageAttestor::new(db)),
        );
        let _ = state.lineage_registry.set(registry.seal());

        let response = readiness_handler(State(Arc::new(state)))
            .await
            .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let json = response_json(response).await;

        assert_eq!(json["status"], "ready");
        assert_eq!(json["lineage"], "attested");
    }

    #[tokio::test]
    async fn readiness_reports_missing_lineage_per_store() {
        let db = Database::in_memory("readiness-missing-lineage")
            .await
            .expect("open sqlite database");
        ensure_table(&db).await.expect("bootstrap lineage table");
        let pool = sqlite_pool("readiness-missing-lineage-global").await;
        let state = test_state(pool, false);
        let mut registry = LineageRegistryBuilder::default();
        registry.register_probe(
            DurableStore::Inbox,
            Arc::new(DatabaseLineageAttestor::new(db)),
        );
        let _ = state.lineage_registry.set(registry.seal());

        let response = readiness_handler(State(Arc::new(state)))
            .await
            .into_response();
        let json = response_json(response).await;

        assert_eq!(json["status"], "not_ready");
        assert_eq!(json["lineage"]["inbox"], "missing_lineage");
    }

    #[tokio::test]
    async fn definitive_live_failure_latches_and_demotes_a_serving_node() {
        let db = Database::in_memory("readiness-live-drift")
            .await
            .expect("open sqlite database");
        ensure_table(&db).await.expect("bootstrap lineage table");
        let pool = sqlite_pool("readiness-live-drift-global").await;
        let state = Arc::new(test_state(pool, false));
        let mut registry = LineageRegistryBuilder::default();
        registry.register_probe(
            DurableStore::Inbox,
            Arc::new(DatabaseLineageAttestor::new(db)),
        );
        let _ = state.lineage_registry.set(registry.seal());
        // Production invariant the latch keys on: a serving node's startup
        // attestation passed.
        let _ = state.lineage_startup.set(LineageReport::default());
        assert!(state.node_lifecycle.is_ready());

        let response = readiness_handler(State(Arc::clone(&state)))
            .await
            .into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);

        // The definitive failure latched the lifecycle: the node is demoted
        // out of Serving (sockets revoked) and can never be re-promoted.
        assert!(!state.node_lifecycle.is_ready());
        assert!(state.node_lifecycle.startup_blocked());
        state.node_lifecycle.serve();
        assert!(!state.node_lifecycle.is_ready());

        // Subsequent probes keep reporting the latching failure.
        let response = readiness_handler(State(Arc::clone(&state)))
            .await
            .into_response();
        let json = response_json(response).await;
        assert_eq!(json["status"], "not_ready");
        assert_eq!(json["lineage"]["inbox"], "missing_lineage");
    }

    #[tokio::test]
    async fn readiness_rejects_clustered_sqlite_store() {
        let db = Database::in_memory("readiness-clustered-sqlite")
            .await
            .expect("open sqlite database");
        enroll(&db, &configured_lineage())
            .await
            .expect("enroll lineage");
        let pool = sqlite_pool("readiness-clustered-sqlite-global").await;
        let state = test_state(pool, true);
        let mut registry = LineageRegistryBuilder::default();
        registry.register_probe(
            DurableStore::Mam,
            Arc::new(DatabaseLineageAttestor::new(db)),
        );
        let _ = state.lineage_registry.set(registry.seal());

        let response = readiness_handler(State(Arc::new(state)))
            .await
            .into_response();
        let json = response_json(response).await;

        assert_eq!(json["status"], "not_ready");
        assert_eq!(json["lineage"]["mam"], "clustered_sqlite");
    }

    #[tokio::test]
    async fn readiness_rejects_deployment_uuid_mismatch() {
        let db = Database::in_memory("readiness-deployment-mismatch")
            .await
            .expect("open sqlite database");
        enroll(&db, &configured_lineage())
            .await
            .expect("enroll lineage");
        let pool = sqlite_pool("readiness-deployment-mismatch-global").await;
        let mut state = test_state(pool, false);
        state.lineage_config = LineageConfig {
            deployment_uuid: Some(
                DeploymentUuid::from_str("018f47b2-4b2e-7a3a-9a4c-52a5a6a90002")
                    .expect("valid mismatch UUID"),
            ),
            action: None,
        };
        let mut registry = LineageRegistryBuilder::default();
        registry.register_probe(
            DurableStore::Global,
            Arc::new(DatabaseLineageAttestor::new(db)),
        );
        let _ = state.lineage_registry.set(registry.seal());

        let response = readiness_handler(State(Arc::new(state)))
            .await
            .into_response();
        let json = response_json(response).await;

        assert_eq!(json["status"], "not_ready");
        assert_eq!(json["lineage"]["global"], "deployment_uuid_mismatch");
    }

    #[tokio::test]
    async fn readiness_returns_probe_timeout_when_attestor_is_slow() {
        let pool = sqlite_pool("readiness-probe-timeout").await;
        let state = test_state(pool, false);
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (_release_tx, release_rx) = tokio::sync::oneshot::channel();
        let mut registry = LineageRegistryBuilder::default();
        registry.register_probe(
            DurableStore::Global,
            Arc::new(GateAttestor::success(started_tx, release_rx)),
        );
        let _ = state.lineage_registry.set(registry.seal());

        let response = readiness_handler(State(Arc::new(state)))
            .await
            .into_response();
        let _ = started_rx.await;
        let json = response_json(response).await;

        assert_eq!(json["status"], "not_ready");
        assert_eq!(json["lineage"]["global"], "probe_timeout");
    }

    #[tokio::test]
    async fn readiness_revokes_probe_when_lifecycle_changes_during_lineage_attestation() {
        let pool = sqlite_pool("readiness-lifecycle-revoked").await;
        let state = Arc::new(test_state(pool, false));
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let mut registry = LineageRegistryBuilder::default();
        registry.register_probe(
            DurableStore::Global,
            Arc::new(GateAttestor::success(started_tx, release_rx)),
        );
        let _ = state.lineage_registry.set(registry.seal());

        let worker_state = Arc::clone(&state);
        let readiness =
            tokio::spawn(
                async move { readiness_handler(State(worker_state)).await.into_response() },
            );

        started_rx.await.expect("lineage probe started");
        state.node_lifecycle.begin_fenced_recovery();
        let _ = release_tx.send(());
        let response = readiness.await.expect("readiness task");
        let json = response_json(response).await;

        assert_eq!(json["status"], "not_ready");
        assert_eq!(json["admission"], "FencedRecovering");
    }

    /// Global pool plus an attested lineage store on a separate database, so
    /// readiness reaches its database arm and only the global pool's health
    /// decides the outcome.
    async fn attested_state_with_global(pool: Arc<DatabasePool>, name: &str) -> Arc<AppState> {
        let lineage_db = Database::in_memory(name)
            .await
            .expect("open lineage database");
        enroll(&lineage_db, &configured_lineage())
            .await
            .expect("enroll lineage");
        let state = test_state(pool, false);
        let mut registry = LineageRegistryBuilder::default();
        registry.register_probe(
            DurableStore::Global,
            Arc::new(DatabaseLineageAttestor::new(lineage_db)),
        );
        let _ = state.lineage_registry.set(registry.seal());
        crate::server::liveness::spawn_runtime_progress_heartbeat(&state.runtime_progress);
        Arc::new(state)
    }

    #[tokio::test(start_paused = true)]
    async fn liveness_reports_a_stalled_runtime() {
        let progress = RuntimeProgress::new();
        let lifecycle = crate::clustering::NodeLifecycle::new();
        assert_eq!(liveness_response(&progress, &lifecycle).0, StatusCode::OK);

        tokio::time::advance(RUNTIME_PROGRESS_STALL_LIMIT + std::time::Duration::from_secs(1))
            .await;
        let (status, Json(body)) = liveness_response(&progress, &lifecycle);
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["status"], "unhealthy");
        assert_eq!(body["error"], "runtime_stalled");
        assert_eq!(body["stalled_ms"], 11_000);

        progress.record();
        assert_eq!(liveness_response(&progress, &lifecycle).0, StatusCode::OK);
    }

    #[tokio::test]
    async fn liveness_fails_once_a_fatal_terminal_fence_has_finished() {
        let progress = RuntimeProgress::new();
        let lifecycle = crate::clustering::NodeLifecycle::new();

        // A fatal fence still being drained is not terminal yet.
        lifecycle.fatal_fence_token().cancel();
        lifecycle.begin_fenced_recovery();
        assert_eq!(liveness_response(&progress, &lifecycle).0, StatusCode::OK);

        lifecycle.mark_terminal_fence_finished();
        let (status, Json(body)) = liveness_response(&progress, &lifecycle);
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["status"], "unhealthy");
        assert_eq!(body["error"], "terminally_fenced");
        assert!(body.get("stalled_ms").is_none());
    }

    #[tokio::test]
    async fn liveness_stays_up_after_an_ordinary_clustering_stop() {
        // `TerminalFenceContext::finish` also runs when clustering stops
        // without a fatal fence (process shutdown): that must not read as
        // terminally fenced. Exception: a shutdown that finds the lease
        // unavailable cancels the fatal fence before `finish`
        // (`TerminalFenceContext::shutdown`), so `/health` returns 503 —
        // harmless during a process stop, and the intended restart when only
        // the clustering scope stopped.
        let progress = RuntimeProgress::new();
        let lifecycle = crate::clustering::NodeLifecycle::new();
        lifecycle.begin_fenced_recovery();
        lifecycle.mark_terminal_fence_finished();
        assert!(!lifecycle.is_terminally_fenced());
        assert_eq!(liveness_response(&progress, &lifecycle).0, StatusCode::OK);
    }

    #[tokio::test]
    async fn liveness_fails_when_clustering_stopped_while_the_process_runs() {
        let progress = RuntimeProgress::new();
        let lifecycle = crate::clustering::NodeLifecycle::new();
        let process_stop = tokio_util::sync::CancellationToken::new();
        let clustering_stop = process_stop.child_token();
        lifecycle.bind_clustering_scope(process_stop.clone(), clustering_stop.clone());

        // Clustering stopped but the node-lease loop is still draining.
        clustering_stop.cancel();
        assert_eq!(liveness_response(&progress, &lifecycle).0, StatusCode::OK);

        lifecycle.mark_node_lease_exited();
        let (status, Json(body)) = liveness_response(&progress, &lifecycle);
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["status"], "unhealthy");
        assert_eq!(body["error"], "clustering_stopped");
    }

    #[tokio::test]
    async fn liveness_stays_up_when_the_process_itself_is_stopping() {
        let progress = RuntimeProgress::new();
        let lifecycle = crate::clustering::NodeLifecycle::new();
        let process_stop = tokio_util::sync::CancellationToken::new();
        let clustering_stop = process_stop.child_token();
        lifecycle.bind_clustering_scope(process_stop.clone(), clustering_stop.clone());

        process_stop.cancel();
        lifecycle.mark_node_lease_exited();
        assert!(clustering_stop.is_cancelled());
        assert!(!lifecycle.is_clustering_stopped_while_process_runs());
        assert_eq!(liveness_response(&progress, &lifecycle).0, StatusCode::OK);
    }

    #[tokio::test]
    async fn liveness_ignores_a_node_lease_exit_without_clustering() {
        // No clustering scope bound (non-clustered deployment).
        let progress = RuntimeProgress::new();
        let lifecycle = crate::clustering::NodeLifecycle::new();
        lifecycle.mark_node_lease_exited();
        assert_eq!(liveness_response(&progress, &lifecycle).0, StatusCode::OK);
    }

    #[tokio::test]
    async fn liveness_handler_reads_the_app_state_lifecycle() {
        let state = Arc::new(test_state(
            sqlite_pool("liveness-terminal-fence").await,
            false,
        ));
        crate::server::liveness::spawn_runtime_progress_heartbeat(&state.runtime_progress);
        let live = health_handler(State(Arc::clone(&state)))
            .await
            .into_response();
        assert_eq!(live.status(), StatusCode::OK);

        state.node_lifecycle.fatal_fence_token().cancel();
        state.node_lifecycle.mark_terminal_fence_finished();
        let live = health_handler(State(Arc::clone(&state)))
            .await
            .into_response();
        assert_eq!(live.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response_json(live).await["error"], "terminally_fenced");
    }

    #[tokio::test]
    async fn liveness_ignores_a_closed_database_that_fails_readiness() {
        let pool = sqlite_pool("liveness-closed-global").await;
        let state = attested_state_with_global(pool, "liveness-closed-lineage").await;
        let ready = readiness_handler(State(Arc::clone(&state)))
            .await
            .into_response();
        assert_eq!(
            ready.status(),
            StatusCode::OK,
            "precondition: node is ready"
        );

        state
            .db_pool
            .global()
            .sqlite_pool()
            .expect("sqlite global pool")
            .close()
            .await;

        let live = health_handler(State(Arc::clone(&state)))
            .await
            .into_response();
        assert_eq!(live.status(), StatusCode::OK);
        assert_eq!(response_json(live).await["status"], "healthy");

        let ready = readiness_handler(State(Arc::clone(&state)))
            .await
            .into_response();
        assert_eq!(ready.status(), StatusCode::SERVICE_UNAVAILABLE);
        let json = response_json(ready).await;
        assert_eq!(json["status"], "not_ready");
        assert_eq!(json["database"]["global_healthy"], false);
    }

    #[tokio::test]
    async fn stalled_database_acquisition_fails_readiness_inside_probe_timeout_only() {
        let mut config = DatabaseConfig::new(
            DatabaseDriver::Sqlite,
            "sqlite:file:liveness-stalled-global?mode=memory&cache=shared",
        );
        config.pool_size = 1;
        let pool = Arc::new(
            DatabasePool::try_new(config, PoolConfig)
                .await
                .expect("single-connection sqlite pool"),
        );
        let state = attested_state_with_global(Arc::clone(&pool), "liveness-stalled-lineage").await;
        let global = pool.global().clone();
        // Hold the pool's only connection: every further acquisition waits
        // for the main-pool acquire timeout, exactly like a Postgres outage.
        let held = global.begin().await.expect("hold the only connection");

        let started = std::time::Instant::now();
        let ready = readiness_handler(State(Arc::clone(&state)))
            .await
            .into_response();
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "readiness must answer inside the kubelet's 2 s probe timeout, took {elapsed:?}"
        );
        assert_eq!(ready.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response_json(ready).await["database"]["status"], "timeout");

        // Liveness never queues behind the database.
        let live = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            health_handler(State(Arc::clone(&state))),
        )
        .await
        .expect("liveness must not wait for a database connection")
        .into_response();
        assert_eq!(live.status(), StatusCode::OK);

        held.rollback().await.expect("release the held connection");
    }

    #[tokio::test]
    async fn readiness_reports_colocation_mismatch_for_distinct_postgres_schemas() {
        let Some(global) = postgres_fixture("global").await else {
            return;
        };
        let Some(mam) = postgres_fixture("mam").await else {
            drop_postgres_fixture(global).await;
            return;
        };
        enroll(&global.db, &configured_lineage())
            .await
            .expect("enroll global lineage");
        enroll(&mam.db, &configured_lineage())
            .await
            .expect("enroll MAM lineage");

        let pool = sqlite_pool("readiness-colocation-mismatch").await;
        let state = test_state(pool, true);
        let mut registry = LineageRegistryBuilder::default();
        registry.register_database(DurableStore::Global, global.db.clone());
        registry.register_database(DurableStore::Mam, mam.db.clone());
        let _ = state.lineage_registry.set(registry.seal());

        let response = readiness_handler(State(Arc::new(state)))
            .await
            .into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let json = response_json(response).await;

        assert_eq!(json["status"], "not_ready");
        assert_eq!(json["lineage"]["mam"], "colocation_mismatch");

        drop_postgres_fixture(mam).await;
        drop_postgres_fixture(global).await;
    }
}
