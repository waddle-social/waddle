//! XMPP metrics for observability.
//!
//! These metrics follow the naming conventions from ADR-0014.
//! Uses the global OpenTelemetry meter provider which must be initialized
//! by the host application (waddle-server).
//!
//! These instruments predate the create-at-increment macros in [`crate::telemetry`].
//! Their `kind`, `payload_ns`, `type`, `direction`, `mechanism`, `result`, `actor`,
//! `operation`, `class`, `reason`, and `transport` attributes therefore bypass the
//! [`crate::telemetry::attributes`] allowlist by construction. This is an intentional
//! legacy exception slated for migration under #1330, not a pattern for new metrics.

use opentelemetry::metrics::{Counter, Gauge, Histogram, Meter};
use opentelemetry::KeyValue;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use crate::telemetry::attributes::{MetricAttribute, TenantLabel};

static METER: OnceLock<Meter> = OnceLock::new();

/// Per-pod running total of MUC occupants (nicks) across every active
/// room on this process. Occupancy changes happen inside independent
/// per-room actors, so the pod-wide gauge value cannot be read cheaply
/// from any single room; instead each occupancy change contributes a
/// signed delta here and republishes the resulting total. See
/// [`adjust_muc_occupant_total`].
static MUC_OCCUPANT_TOTAL: AtomicI64 = AtomicI64::new(0);

/// Per-pod count of active MUC rooms, published by the room-registry
/// actor (which serializes its own room-map mutations) after every
/// insert/remove. Read by the observable rooms gauge.
static MUC_ROOMS_ACTIVE: AtomicI64 = AtomicI64::new(0);

/// Per-pod count of registered connections, adjusted with ±1 deltas at
/// exactly the seams that bump the legacy connected-users counter
/// (register, unregister, and stale-channel eviction). Read by the
/// observable connections gauge.
///
/// Kept per `tenant` label (a served tenant id or `unknown`, see
/// [`TenantLabel`]); the label space is bounded by
/// [`crate::telemetry::attributes::MAX_TENANT_LABELS`]. An entry stays at
/// zero once its tenant has had a connection, so the series reports 0
/// rather than disappearing.
static CONNECTIONS_ACTIVE: Mutex<BTreeMap<&'static str, i64>> = Mutex::new(BTreeMap::new());

fn meter() -> &'static Meter {
    METER.get_or_init(|| opentelemetry::global::meter("waddle-xmpp"))
}

// ============================================================================
// Counters (Cumulative)
// ============================================================================

/// Counter for XMPP stanzas processed.
pub fn stanzas_processed() -> Counter<u64> {
    meter()
        .u64_counter("xmpp.stanzas.processed")
        .with_description("Total XMPP stanzas processed")
        // UCUM annotation; a bare noun would suffix the exported name.
        .with_unit("{stanza}")
        .build()
}

/// Counter for authentication attempts.
pub fn auth_attempts() -> Counter<u64> {
    meter()
        .u64_counter("xmpp.auth.attempts")
        .with_description("Total authentication attempts")
        .with_unit("{attempt}")
        .build()
}

/// Counter for MUC messages.
pub fn muc_messages() -> Counter<u64> {
    meter()
        .u64_counter("xmpp.muc.messages")
        .with_description("Total MUC messages sent")
        .with_unit("{message}")
        .build()
}

/// Counter for MUC presence events (joins/leaves).
pub fn muc_presence_events() -> Counter<u64> {
    meter()
        .u64_counter("xmpp.muc.presence")
        .with_description("Total MUC presence events (joins and leaves)")
        .with_unit("{event}")
        .build()
}

// ============================================================================
// Gauges (Current State)
// ============================================================================

/// The three pod-wide occupancy gauges are **observable**: their values
/// live in process atomics mutated at the state-change seams, and the
/// SDK reads the atomics at collection time via callbacks. A callback
/// read cannot interleave with another writer's `record` the way a
/// synchronous last-value gauge can (write A computes 1, write B
/// computes and records 2, write A records 1 → stale forever), so the
/// exported sample always reflects the latest total.
///
/// Registered lazily on the first state change (create-at-increment,
/// same rule as the macros); the instruments are held here so the
/// callbacks stay alive for the process lifetime.
fn ensure_pod_gauges() {
    static GAUGES: OnceLock<[opentelemetry::metrics::ObservableGauge<i64>; 3]> = OnceLock::new();
    GAUGES.get_or_init(|| {
        [
            meter()
                .i64_observable_gauge("xmpp.connections.active")
                .with_description("Current number of active XMPP connections")
                // UCUM annotation: dropped by Prometheus name normalization,
                // so the backend series is exactly `xmpp_connections_active`
                // — the source the `waddle_connected_users` alias records
                // from (#1330). A bare unit would suffix the name.
                .with_unit("{connection}")
                .with_callback(|observer| {
                    let Ok(connections) = CONNECTIONS_ACTIVE.lock() else {
                        return;
                    };
                    for (tenant, count) in connections.iter() {
                        observer.observe(
                            *count,
                            &[
                                KeyValue::new("transport", "websocket"),
                                KeyValue::new(crate::telemetry::attributes::TENANT_KEY, *tenant),
                            ],
                        );
                    }
                })
                .build(),
            meter()
                .i64_observable_gauge("xmpp.muc.rooms.active")
                .with_description("Current number of active MUC rooms")
                // UCUM annotation (dropped by name normalization → the
                // backend series is `xmpp_muc_rooms_active`; #1330/#1424).
                .with_unit("{room}")
                .with_callback(|observer| {
                    observer.observe(MUC_ROOMS_ACTIVE.load(Ordering::Relaxed), &[]);
                })
                .build(),
            meter()
                .i64_observable_gauge("xmpp.muc.occupants")
                .with_description("Current number of MUC occupants")
                // UCUM annotation; a bare noun would suffix the exported name.
                .with_unit("{user}")
                .with_callback(|observer| {
                    observer.observe(MUC_OCCUPANT_TOTAL.load(Ordering::Relaxed), &[]);
                })
                .build(),
        ]
    });
}

// ============================================================================
// Histograms (Latency)
// ============================================================================

/// Histogram for stanza processing latency.
pub fn stanza_latency() -> Histogram<f64> {
    meter()
        .f64_histogram("xmpp.stanza.latency")
        .with_description("XMPP stanza processing latency")
        .with_unit("ms")
        .build()
}

/// Gauge for actor mailbox depth.
pub fn actor_mailbox_depth() -> Gauge<i64> {
    meter()
        .i64_gauge("xmpp.actor.mailbox.depth")
        .with_description("Current actor mailbox depth")
        .with_unit("{message}")
        .build()
}

/// Histogram for actor mailbox request latency.
pub fn actor_mailbox_latency() -> Histogram<f64> {
    meter()
        .f64_histogram("xmpp.actor.mailbox.latency")
        .with_description("Actor mailbox request latency")
        .with_unit("ms")
        .build()
}

/// Counter for actor-path dropped requests.
pub fn actor_dropped_requests() -> Counter<u64> {
    meter()
        .u64_counter("xmpp.actor.requests.dropped")
        .with_description("Actor requests dropped due to backpressure or actor shutdown")
        .with_unit("{request}")
        .build()
}

/// Counter for actor-path mailbox/reply timeouts.
pub fn actor_request_timeouts() -> Counter<u64> {
    meter()
        .u64_counter("xmpp.actor.requests.timeout")
        .with_description("Actor requests timed out waiting on mailbox or reply")
        .with_unit("{request}")
        .build()
}

/// Counter for per-stanza dispatch wedge-backstop timeouts (#808).
///
/// Distinct axis from [`actor_request_timeouts`] (which is keyed by actor): this
/// counts inbound stanzas whose handler exceeded the per-connection
/// frame-loop budget, keyed by stanza kind and payload namespace, so the
/// namespace distribution reveals *which* handler family wedged.
///
/// The unit is the UCUM annotation `{stanza}` — annotations are dropped by
/// OTLP→Prometheus name normalization, so the Grafana/Mimir series is
/// `xmpp_stanza_handler_timeout_total`. (#1136: with the previous bare
/// `stanza` unit the normalizer suffixed it into the name, producing
/// `xmpp_stanza_handler_timeout_stanza_total` — which is why the expected
/// query never found the signal.)
pub fn stanza_handler_timeouts() -> Counter<u64> {
    meter()
        .u64_counter("xmpp.stanza.handler.timeout")
        .with_description("Inbound stanza handlers that exceeded the per-connection wedge backstop")
        .with_unit("{stanza}")
        .build()
}

/// Counter for actors a registry found dead. The registry drops its
/// reference and fails the caller; nothing is respawned here.
pub fn actor_dead_detected() -> Counter<u64> {
    meter()
        .u64_counter("xmpp.actor.dead_detected")
        .with_description("Actors a registry found dead and removed without respawning")
        .with_unit("{actor}")
        .build()
}

// ============================================================================
// Metric Recording Helpers
// ============================================================================

/// Record a stanza being processed.
pub fn record_stanza(stanza_type: &str, direction: &str, tenant: TenantLabel) {
    stanzas_processed().add(
        1,
        &[
            KeyValue::new("type", stanza_type.to_string()),
            KeyValue::new("direction", direction.to_string()),
            tenant.key_value(),
        ],
    );
}

/// Record an authentication attempt.
pub fn record_auth_attempt(mechanism: &str, success: bool) {
    auth_attempts().add(
        1,
        &[
            KeyValue::new("mechanism", mechanism.to_string()),
            KeyValue::new("result", if success { "success" } else { "failure" }),
        ],
    );
}

/// Apply a ±1 delta to the per-pod connection count of `tenant`. Call `+1`
/// exactly where a genuinely new registration lands and `-1` on unregister
/// or stale-channel eviction, with the same `tenant` for both.
pub fn adjust_connections_active(tenant: TenantLabel, delta: i64) {
    if let Ok(mut connections) = CONNECTIONS_ACTIVE.lock() {
        *connections.entry(tenant.as_str()).or_insert(0) += delta;
    }
    ensure_pod_gauges();
}

/// Register the pod-wide observable gauges eagerly at startup, after the
/// global meter provider is installed. Without this, a pod with zero
/// churn exports no series at all — and with the legacy always-rendered
/// text families retired (#1330), PromQL cannot tell "0 connections"
/// from "gauge never registered": the `waddle_connected_users` alias
/// would read absent instead of 0. The lazy `ensure_pod_gauges()` calls
/// on the mutation paths stay as the safety net for hosts that never
/// call this.
pub fn init_pod_gauges() {
    if let Ok(mut connections) = CONNECTIONS_ACTIVE.lock() {
        connections
            .entry(TenantLabel::UNKNOWN.as_str())
            .or_insert(0);
    }
    ensure_pod_gauges();
}

/// Publish the current number of active MUC rooms on this pod. Called by
/// the room-registry actor after every room-map mutation — the actor
/// serializes those, so a plain store is race-free. No attributes: the
/// room JID is unbounded and never a metric dimension.
pub fn publish_muc_rooms_active(count: i64) {
    MUC_ROOMS_ACTIVE.store(count, Ordering::Relaxed);
    ensure_pod_gauges();
}

/// Record stanza processing latency in milliseconds.
pub fn record_stanza_latency(latency_ms: f64, stanza_type: &str, tenant: TenantLabel) {
    stanza_latency().record(
        latency_ms,
        &[
            KeyValue::new("type", stanza_type.to_string()),
            tenant.key_value(),
        ],
    );
}

/// Record actor mailbox depth.
pub fn record_actor_mailbox_depth(actor: &str, message_class: &str, depth: i64, max_capacity: i64) {
    actor_mailbox_depth().record(
        depth,
        &[
            KeyValue::new("actor", actor.to_string()),
            KeyValue::new("class", message_class.to_string()),
            KeyValue::new("max_capacity", max_capacity),
        ],
    );
}

/// Record actor request latency in milliseconds.
pub fn record_actor_mailbox_latency(
    actor: &str,
    operation: &str,
    message_class: &str,
    latency_ms: f64,
) {
    actor_mailbox_latency().record(
        latency_ms,
        &[
            KeyValue::new("actor", actor.to_string()),
            KeyValue::new("operation", operation.to_string()),
            KeyValue::new("class", message_class.to_string()),
        ],
    );
}

/// Record a dropped actor request.
pub fn record_actor_request_dropped(
    actor: &str,
    operation: &str,
    message_class: &str,
    reason: &str,
) {
    actor_dropped_requests().add(
        1,
        &[
            KeyValue::new("actor", actor.to_string()),
            KeyValue::new("operation", operation.to_string()),
            KeyValue::new("class", message_class.to_string()),
            KeyValue::new("reason", reason.to_string()),
        ],
    );
}

/// Record an actor request timeout.
pub fn record_actor_request_timeout(actor: &str, operation: &str, message_class: &str) {
    actor_request_timeouts().add(
        1,
        &[
            KeyValue::new("actor", actor.to_string()),
            KeyValue::new("operation", operation.to_string()),
            KeyValue::new("class", message_class.to_string()),
        ],
    );
}

/// Record a per-stanza dispatch wedge-backstop timeout (#808), keyed by stanza
/// kind (`iq`/`message`/`presence`) and the payload namespace.
pub fn record_stanza_handler_timeout(stanza_kind: &str, payload_ns: &str, tenant: TenantLabel) {
    stanza_handler_timeouts().add(
        1,
        &[
            KeyValue::new("kind", stanza_kind.to_string()),
            KeyValue::new("payload_ns", payload_ns.to_string()),
            tenant.key_value(),
        ],
    );
}

/// Record that a registry found one of its actors dead and removed it.
pub fn record_actor_dead_detected(actor: &str, reason: &str) {
    actor_dead_detected().add(
        1,
        &[
            KeyValue::new("actor", actor.to_string()),
            KeyValue::new("reason", reason.to_string()),
        ],
    );
}

/// Record one MUC groupchat message accepted for room fanout.
pub fn record_muc_message() {
    muc_messages().add(1, &[]);
}

/// Record a MUC presence event (join or leave).
///
/// `event_type` is a bounded label (`"join"` / `"leave"`); the room JID
/// is deliberately not an attribute — it is unbounded and belongs on
/// spans/logs per the cardinality budget (`telemetry` module docs).
pub fn record_muc_presence(event_type: &str) {
    muc_presence_events().add(1, &[KeyValue::new("event", event_type.to_string())]);
}

/// Apply a signed occupancy `delta` to the per-pod running total. Call
/// with `+1` when a join adds a brand-new occupant, `-1` when a leave
/// removes an occupant's last session, and `0` for multi-session joins /
/// partial leaves that leave the occupant set unchanged (pass the
/// pre/post occupant-count diff and this holds automatically). The
/// observable occupants gauge reads the atomic at collection time, so
/// concurrent adjustments from independent room actors can never publish
/// a stale total.
pub fn adjust_muc_occupant_total(delta: i64) {
    MUC_OCCUPANT_TOTAL.fetch_add(delta, Ordering::Relaxed);
    ensure_pod_gauges();
}

#[cfg(test)]
pub(crate) fn muc_occupant_total_for_test() -> i64 {
    MUC_OCCUPANT_TOTAL.load(Ordering::Relaxed)
}

/// Record the durable commit that gates an ephemeral MUC projection.
/// End-to-end duration of one occupancy handler turn (join / leave), from
/// message receipt to reply, including preflight, admission checks, the
/// projection commit and the in-memory apply. Records on drop so every exit
/// path is measured.
pub struct MucOccupancyHandlerTimer {
    op: &'static str,
    started: std::time::Instant,
}

impl MucOccupancyHandlerTimer {
    pub fn start(op: &'static str) -> Self {
        Self {
            op,
            started: std::time::Instant::now(),
        }
    }
}

impl Drop for MucOccupancyHandlerTimer {
    fn drop(&mut self) {
        meter()
            .f64_histogram("waddle.muc.occupancy.handler.duration")
            .with_description("Seconds from occupancy message receipt to reply")
            .with_unit("s")
            .with_boundaries(crate::telemetry::SECOND_SCALE_BUCKETS.to_vec())
            .build()
            .record(
                self.started.elapsed().as_secs_f64(),
                &[KeyValue::new("op", self.op)],
            );
    }
}

/// Wall-clock duration of one projection commit attempt (success or failure).
pub fn record_muc_projection_commit_duration(projection: &str, seconds: f64) {
    meter()
        .f64_histogram("waddle.muc.projection.commit.duration")
        .with_description("Seconds spent committing a MUC projection revision")
        .with_unit("s")
        .with_boundaries(crate::telemetry::SECOND_SCALE_BUCKETS.to_vec())
        .build()
        .record(
            seconds,
            &[KeyValue::new("projection", projection.to_string())],
        );
}

pub fn record_muc_projection_commit(projection: &str, outcome: &str) {
    meter()
        .u64_counter("waddle.muc.projection.commit")
        .with_description("Durable commits authorizing MUC projections")
        .build()
        .add(
            1,
            &[
                KeyValue::new("projection", projection.to_string()),
                KeyValue::new("outcome", outcome.to_string()),
            ],
        );
}

/// Record a rejected one-use MUC projection authorization.
pub fn record_muc_projection_refused(cause: &str) {
    meter()
        .u64_counter("waddle.muc.projection.refused")
        .with_description("Rejected MUC projection authorizations")
        .build()
        .add(1, &[KeyValue::new("cause", cause.to_string())]);
}

// ============================================================================
// Extension Enrichment Metrics
// ============================================================================

/// Histogram for extension enrichment latency.
pub fn extension_enrichment_latency() -> Histogram<f64> {
    meter()
        .f64_histogram("xmpp.extensions.enrichment.latency")
        .with_description("Runtime extension link enrichment latency")
        .with_unit("ms")
        .build()
}

/// Counter for extension embeds added to messages.
pub fn extension_embeds_added() -> Counter<u64> {
    meter()
        .u64_counter("xmpp.extensions.embeds.added")
        .with_description("Extension embed elements added to messages")
        .with_unit("{embed}")
        .build()
}

/// Record an extension enrichment event.
pub fn record_extension_enrichment(latency_ms: f64, embeds: u64) {
    extension_enrichment_latency().record(latency_ms, &[]);
    if embeds > 0 {
        extension_embeds_added().add(embeds, &[]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::test_support;

    #[tokio::test]
    async fn record_muc_presence_emits_bounded_event_label() {
        let guard = test_support::acquire().await;
        record_muc_presence("join");
        record_muc_presence("join");
        record_muc_presence("leave");

        assert_eq!(
            guard.counter_sum("xmpp.muc.presence", &[("event", "join")]),
            Some(2),
        );
        assert_eq!(
            guard.counter_sum("xmpp.muc.presence", &[("event", "leave")]),
            Some(1),
        );
    }

    #[tokio::test]
    async fn adjust_muc_occupant_total_publishes_running_total_gauge() {
        let guard = test_support::acquire().await;
        // A brand-new occupant, then a multi-session join (delta 0), then
        // a leave that removed the last session.
        adjust_muc_occupant_total(1);
        adjust_muc_occupant_total(0);
        adjust_muc_occupant_total(-1);

        assert!(
            guard
                .metric_names()
                .contains(&"xmpp.muc.occupants".to_string()),
            "occupants gauge must export after an adjustment",
        );
    }

    #[tokio::test]
    async fn record_muc_rooms_active_emits_gauge() {
        let guard = test_support::acquire().await;
        publish_muc_rooms_active(3);

        assert!(
            guard
                .metric_names()
                .contains(&"xmpp.muc.rooms.active".to_string()),
            "rooms-active gauge must export after a publication",
        );
    }

    #[tokio::test]
    async fn record_connection_count_emits_transport_gauge() {
        let guard = test_support::acquire().await;
        adjust_connections_active(TenantLabel::UNKNOWN, 7);

        assert!(
            guard
                .metric_names()
                .contains(&"xmpp.connections.active".to_string()),
            "connections gauge must export after an adjustment",
        );
    }

    #[tokio::test]
    async fn connections_gauge_is_per_served_tenant_and_unknown_otherwise() {
        use waddle_broker_core::identity::TenantId;

        let guard = test_support::acquire().await;
        let acme = TenantId::parse("gauge-acme.example").expect("tenant id");
        let globex = TenantId::parse("gauge-globex.example").expect("tenant id");
        let stranger = TenantId::parse("gauge-stranger.example").expect("tenant id");
        crate::telemetry::attributes::set_served_tenants([&acme, &globex]);
        // Other tests of this binary share the process-global `unknown`
        // series, so assert its change rather than its absolute value.
        let unknown_before = CONNECTIONS_ACTIVE
            .lock()
            .expect("connections lock")
            .get("unknown")
            .copied()
            .unwrap_or(0);

        adjust_connections_active(TenantLabel::of(&acme), 2);
        adjust_connections_active(TenantLabel::of(&globex), 1);
        // A tenant this process does not serve, and a path with no tenant
        // at all, land on the single `unknown` series.
        adjust_connections_active(TenantLabel::of(&stranger), 1);
        adjust_connections_active(TenantLabel::of_optional(None), 1);
        adjust_connections_active(TenantLabel::of(&acme), -1);

        let samples = guard
            .i64_gauge_samples("xmpp.connections.active")
            .expect("connections gauge exported");
        let value_of = |tenant: &str| {
            samples
                .iter()
                .find(|(_, attributes)| {
                    attributes.contains(&("tenant".to_string(), tenant.to_string()))
                })
                .map(|(value, _)| *value)
        };
        assert_eq!(value_of("gauge-acme.example"), Some(1));
        assert_eq!(value_of("gauge-globex.example"), Some(1));
        assert_eq!(value_of("unknown"), Some(unknown_before + 2));
        assert_eq!(value_of("gauge-stranger.example"), None);
        // Every series carries the transport and the tenant, nothing else.
        for (_, attributes) in &samples {
            let keys: Vec<&str> = attributes.iter().map(|(key, _)| key.as_str()).collect();
            assert_eq!(keys, ["tenant", "transport"], "{attributes:?}");
        }

        adjust_connections_active(TenantLabel::of(&acme), -1);
        adjust_connections_active(TenantLabel::of(&globex), -1);
        adjust_connections_active(TenantLabel::UNKNOWN, -2);
        crate::telemetry::attributes::set_served_tenants([]);
    }

    #[tokio::test]
    async fn init_pod_gauges_exports_zero_valued_series_without_churn() {
        let guard = test_support::acquire().await;
        init_pod_gauges();

        // A churn-free pod must still export every pod gauge so PromQL
        // (and the waddle_connected_users alias) reads 0, not absent.
        let names = guard.metric_names();
        for gauge in [
            "xmpp.connections.active",
            "xmpp.muc.rooms.active",
            "xmpp.muc.occupants",
        ] {
            assert!(
                names.contains(&gauge.to_string()),
                "{gauge} must export after eager init, before any churn",
            );
        }
    }

    #[tokio::test]
    async fn record_auth_attempt_labels_outcome() {
        let guard = test_support::acquire().await;
        record_auth_attempt("SCRAM-SHA-256", true);
        record_auth_attempt("SCRAM-SHA-256", false);

        assert_eq!(
            guard.counter_sum(
                "xmpp.auth.attempts",
                &[("mechanism", "SCRAM-SHA-256"), ("result", "success")],
            ),
            Some(1),
        );
        assert_eq!(
            guard.counter_sum(
                "xmpp.auth.attempts",
                &[("mechanism", "SCRAM-SHA-256"), ("result", "failure")],
            ),
            Some(1),
        );
    }

    #[tokio::test]
    async fn record_extension_enrichment_counts_only_added_embeds() {
        let guard = test_support::acquire().await;
        // A zero-embed pass records latency but must not touch the embed
        // counter; a two-embed pass adds two.
        record_extension_enrichment(1.5, 0);
        record_extension_enrichment(2.0, 2);

        assert_eq!(
            guard.counter_sum("xmpp.extensions.embeds.added", &[]),
            Some(2),
        );
        assert_eq!(
            guard.histogram_count("xmpp.extensions.enrichment.latency", &[]),
            Some(2),
        );
    }

    #[tokio::test]
    async fn stanza_handler_timeout_exports_canonical_counter_contract() {
        let guard = test_support::acquire().await;
        record_stanza_handler_timeout("iq", "urn:test:wedged", TenantLabel::UNKNOWN);
        record_stanza_handler_timeout("iq", "urn:test:wedged", TenantLabel::UNKNOWN);
        record_stanza_handler_timeout("message", "", TenantLabel::UNKNOWN);

        // #1136: pin the canonical exported series — the name, the UCUM
        // annotation unit, and the two documented attribute axes — so the
        // shape a Prometheus/Grafana query must target is fixed by test,
        // not discovered by log archaeology after a wedge. With `{stanza}`
        // (dropped by Prometheus name normalization) the backend series is
        // `xmpp_stanza_handler_timeout_total`.
        assert_eq!(
            guard.counter_sum(
                "xmpp.stanza.handler.timeout",
                &[("kind", "iq"), ("payload_ns", "urn:test:wedged")],
            ),
            Some(2),
        );
        assert_eq!(
            guard.counter_sum(
                "xmpp.stanza.handler.timeout",
                &[("kind", "message"), ("payload_ns", "")],
            ),
            Some(1),
        );
        assert_eq!(
            guard.metric_unit("xmpp.stanza.handler.timeout").as_deref(),
            Some("{stanza}"),
        );

        // A monotonic u64 sum with exactly the three documented attributes
        // per point (the bounded `tenant` included) — no extra axes may
        // creep in.
        let (monotonic, attribute_counts) = guard
            .counter_shape("xmpp.stanza.handler.timeout")
            .expect("timeout counter must export as a u64 sum");
        assert!(monotonic, "timeout counter must be monotonic");
        assert!(
            attribute_counts.iter().all(|&count| count == 3),
            "timeout attribute schema is exactly kind + payload_ns + tenant: {attribute_counts:?}",
        );
    }

    #[tokio::test]
    async fn all_pre_macro_instruments_export_ucum_unit_annotations() {
        let guard = test_support::acquire().await;

        record_stanza("message", "inbound", TenantLabel::UNKNOWN);
        record_auth_attempt("SCRAM-SHA-256", true);
        record_muc_message();
        record_muc_presence("join");
        adjust_connections_active(TenantLabel::UNKNOWN, 1);
        publish_muc_rooms_active(1);
        adjust_muc_occupant_total(1);
        record_stanza_latency(1.0, "message", TenantLabel::UNKNOWN);
        record_actor_mailbox_depth("user", "request", 1, 32);
        record_actor_mailbox_latency("user", "send", "request", 1.0);
        record_actor_request_dropped("user", "send", "request", "mailbox_full");
        record_actor_request_timeout("user", "send", "request");
        record_stanza_handler_timeout("message", "jabber:client", TenantLabel::UNKNOWN);
        record_actor_dead_detected("user", "panic");
        record_extension_enrichment(1.0, 1);

        const EXPECTED_UNITS: [(&str, &str); 16] = [
            ("xmpp.stanzas.processed", "{stanza}"),
            ("xmpp.auth.attempts", "{attempt}"),
            ("xmpp.muc.messages", "{message}"),
            ("xmpp.muc.presence", "{event}"),
            ("xmpp.connections.active", "{connection}"),
            ("xmpp.muc.rooms.active", "{room}"),
            ("xmpp.muc.occupants", "{user}"),
            ("xmpp.stanza.latency", "ms"),
            ("xmpp.actor.mailbox.depth", "{message}"),
            ("xmpp.actor.mailbox.latency", "ms"),
            ("xmpp.actor.requests.dropped", "{request}"),
            ("xmpp.actor.requests.timeout", "{request}"),
            ("xmpp.stanza.handler.timeout", "{stanza}"),
            ("xmpp.actor.dead_detected", "{actor}"),
            ("xmpp.extensions.enrichment.latency", "ms"),
            ("xmpp.extensions.embeds.added", "{embed}"),
        ];

        for (name, expected_unit) in EXPECTED_UNITS {
            assert_eq!(
                guard.metric_unit(name).as_deref(),
                Some(expected_unit),
                "unexpected unit for {name}",
            );
        }
    }
}

// Note: GitHub API cache hit/miss and error metrics are tracked via structured
// tracing (warn!/debug! in extension runtime). OTel counters
// can be added here when the github crate gains an opentelemetry dependency.
