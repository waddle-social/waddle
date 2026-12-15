//! Telemetry-foundation tests: every assertion reads exported
//! samples through the in-memory reader seam, never internal state.

use super::attributes::{
    CallControlRateLimitedSurface, Janitor, MessageKind, MetricAttribute, SessionInitFailureReason,
    StanzaErrorCondition, SweepOutcome,
};
use super::test_support;
use super::validate_metric_name;
use async_trait::async_trait;
use std::time::Duration;

#[tokio::test]
async fn push_registration_revocation_is_not_a_provider_failure() {
    let guard = test_support::acquire().await;
    super::reliability::register_reliability_counters();
    super::reliability::increment_push_registration_revoked();

    assert_eq!(
        guard.counter_sum(
            "xmpp.push.disposition",
            &[("disposition", "registration_revoked")]
        ),
        Some(1),
    );
    assert_eq!(
        guard.metric_unit("xmpp.push.disposition"),
        Some("{transition}".into())
    );
    assert_eq!(guard.counter_sum("xmpp.push.failure_class", &[]), Some(0));
    assert_eq!(
        guard.counter_sum(
            "xmpp.push.failure_class",
            &[("failure_class", "proven_refusal")]
        ),
        Some(0)
    );
    assert_eq!(guard.counter_sum("xmpp.push.failure_reason", &[]), Some(0));
}

#[tokio::test]
async fn push_queue_gauges_export_current_state_including_recovery_to_zero() {
    use super::attributes::PushQueue;
    use super::reliability::{record_push_provider_capacity, record_push_queue_snapshot};

    let guard = test_support::acquire().await;
    assert_eq!(guard.gauge_samples("xmpp.push.queue.parked"), None);
    record_push_queue_snapshot(PushQueue::Provider, 8, 2, 100);
    record_push_queue_snapshot(PushQueue::Outbox, 3, 1, 101);
    record_push_provider_capacity(9_000, 1);
    // The real-translator test consumes this same fixture. Bind its units and
    // sample shapes to production instruments, rather than a synthetic copy.
    let contract: serde_json::Value =
        serde_json::from_str(include_str!("push_gauge_contract.json"))
            .expect("gauge contract JSON");
    let entries = contract.as_array().expect("gauge contracts");
    assert_eq!(entries.len(), 5);
    for entry in entries {
        let name = entry["name"].as_str().expect("instrument name");
        let unit = entry["unit"].as_str().expect("instrument unit");
        assert_eq!(guard.metric_unit(name).as_deref(), Some(unit), "{name}");
        let expected_attributes = entry["attributes"].as_object().expect("attributes");
        assert!(
            guard
                .gauge_samples(name)
                .expect("exported gauge")
                .iter()
                .any(|(_, attrs)| {
                    attrs.len() == expected_attributes.len()
                        && attrs.iter().all(|(key, value)| {
                            expected_attributes
                                .get(key)
                                .and_then(serde_json::Value::as_str)
                                == Some(value.as_str())
                        })
                }),
            "{name} fixture attributes must match a real exported sample"
        );
    }
    assert_eq!(
        guard.gauge_samples("xmpp.push.provider.retained_max_per_node"),
        Some(vec![(9_000, vec![])])
    );
    assert_eq!(
        guard
            .gauge_samples("xmpp.push.queue.parked")
            .map(|mut samples| {
                samples.sort_by(|a, b| a.1.cmp(&b.1));
                samples
            }),
        Some(vec![
            (3, vec![("queue".into(), "outbox".into())]),
            (8, vec![("queue".into(), "provider".into())]),
        ])
    );

    record_push_queue_snapshot(PushQueue::Provider, 0, 0, 200);
    record_push_queue_snapshot(PushQueue::Outbox, 0, 0, 201);
    record_push_provider_capacity(0, 0);
    for name in [
        "xmpp.push.queue.parked",
        "xmpp.push.queue.unresolved_failed",
    ] {
        let samples = guard.gauge_samples(name).expect("gauge samples");
        assert_eq!(samples.len(), 2);
        assert!(samples
            .iter()
            .all(|(value, attrs)| *value == 0 && attrs.len() == 1 && attrs[0].0 == "queue"));
        assert_eq!(guard.metric_unit(name), Some("{job}".into()));
        assert_eq!(guard.counter_sum(name, &[]), None);
    }
    assert_eq!(
        guard.gauge_samples("xmpp.push.provider.retained_max_per_node"),
        Some(vec![(0, vec![])])
    );
    assert_eq!(
        guard.gauge_samples("xmpp.push.provider.near_capacity_nodes"),
        Some(vec![(0, vec![])])
    );
    assert_eq!(
        guard.metric_unit("xmpp.push.provider.retained_max_per_node"),
        Some("{job}".into())
    );
    assert_eq!(
        guard.metric_unit("xmpp.push.provider.near_capacity_nodes"),
        Some("{node}".into())
    );
    assert_eq!(
        guard.metric_unit("xmpp.push.queue.snapshot_at"),
        Some("s".into())
    );
    let timestamps = guard
        .gauge_samples("xmpp.push.queue.snapshot_at")
        .expect("timestamps");
    assert!(timestamps.contains(&(200, vec![("queue".into(), "provider".into())])));
    assert!(timestamps.contains(&(201, vec![("queue".into(), "outbox".into())])));
}

#[tokio::test]
async fn companion_gauges_export_labeled_states_and_clear_failure_on_recovery() {
    use super::attributes::{set_served_tenants, SfuLabel, TenantLabel};
    use super::call::{record_companion_snapshot_time, record_companion_status};
    use waddle_broker_core::identity::TenantId;
    use waddle_sfu::{Companion, CompanionState};

    let metrics = test_support::acquire().await;
    let id = TenantId::parse("acme.example").expect("valid tenant id");
    set_served_tenants([&id]);
    let tenant = TenantLabel::of(&id);
    let cases = [
        (TenantLabel::UNKNOWN, SfuLabel::Shared, "unknown", "shared"),
        (
            TenantLabel::UNKNOWN,
            SfuLabel::Dedicated,
            "unknown",
            "dedicated",
        ),
        (tenant, SfuLabel::Dedicated, "acme.example", "dedicated"),
    ];
    let companions = [
        (Companion::Recorder, "recorder"),
        (Companion::Captions, "captions"),
    ];
    let states = [
        (CompanionState::Missing, false, [0, 1, 0, 0]),
        (CompanionState::Failing, false, [0, 0, 1, 0]),
        (CompanionState::Ready, false, [1, 0, 0, 0]),
        (CompanionState::Failing, true, [0, 0, 1, 1]),
        (CompanionState::Missing, true, [0, 1, 0, 1]),
        (CompanionState::Ready, false, [1, 0, 0, 0]),
    ];
    let names = [
        "waddle.call.companion.ready",
        "waddle.call.companion.missing",
        "waddle.call.companion.failing",
        "waddle.call.companion.failed_after_ready",
    ];

    assert_eq!(metrics.gauge_samples(names[0]), None);
    for (tick, (state, failed_after_ready, expected)) in (100..).zip(states) {
        for (tenant, sfu, _, _) in cases {
            for (companion, _) in companions {
                record_companion_status(tenant, sfu, companion, state, failed_after_ready);
            }
        }
        for (tenant, sfu, _, _) in cases {
            record_companion_snapshot_time(tenant, sfu, tick);
        }

        for (name, value) in names.into_iter().zip(expected) {
            let samples = metrics.gauge_samples(name).expect("companion samples");
            assert_eq!(samples.len(), cases.len() * companions.len(), "{name}");
            for (_, _, tenant, sfu) in cases {
                for (_, companion) in companions {
                    assert!(
                        samples.contains(&(
                            value,
                            vec![
                                ("companion".into(), companion.into()),
                                ("sfu".into(), sfu.into()),
                                ("tenant".into(), tenant.into()),
                            ],
                        )),
                        "{name}: {tenant} {sfu} {companion}"
                    );
                }
            }
            assert_eq!(metrics.metric_unit(name), Some("{companion}".into()));
        }
        let mut timestamps = metrics
            .gauge_samples("waddle.call.companion.snapshot_time")
            .expect("companion snapshot times");
        timestamps.sort();
        assert_eq!(
            timestamps,
            vec![
                (
                    tick,
                    vec![
                        ("sfu".into(), "dedicated".into()),
                        ("tenant".into(), "acme.example".into()),
                    ],
                ),
                (
                    tick,
                    vec![
                        ("sfu".into(), "dedicated".into()),
                        ("tenant".into(), "unknown".into()),
                    ],
                ),
                (
                    tick,
                    vec![
                        ("sfu".into(), "shared".into()),
                        ("tenant".into(), "unknown".into()),
                    ],
                ),
            ],
        );
    }
    assert_eq!(
        metrics.metric_unit("waddle.call.companion.snapshot_time"),
        Some("s".into())
    );
    set_served_tenants([]);
}

#[tokio::test]
async fn observed_claim_store_exports_one_sample_per_external_operation() {
    use crate::ownership::{
        verify_resume_identity, ClaimStore, Entity, EntityType, ExactReleaseOutcome,
        InProcessClaimStore, NodeIdentity, ObservedClaimStore, StalePredicate,
    };

    let guard = test_support::acquire().await;
    let store = ObservedClaimStore::new(InProcessClaimStore::new());
    let owner = NodeIdentity::new("owner", "epoch-a");
    let successor = NodeIdentity::new("successor", "epoch-b");
    let entity = |id| Entity::new(EntityType::SmSession, id);

    let acquired = store
        .acquire(&entity("acquire"), &owner)
        .await
        .expect("acquire");
    assert!(store.acquire(&entity("acquire"), &successor).await.is_err());
    let ensured = store
        .ensure_claimed(&entity("ensure"), &owner)
        .await
        .expect("ensure");
    assert!(store
        .fence(&entity("ensure"), &owner, ensured)
        .await
        .expect("fence"));
    assert!(!store
        .fence(&entity("ensure"), &successor, ensured)
        .await
        .expect("rejected fence"));
    let stolen = store
        .steal_stale(
            &entity("acquire"),
            acquired,
            StalePredicate::OwnerStale,
            &successor,
        )
        .await
        .expect("steal stale");
    let jid = "alice@example.com".parse().expect("jid");
    let proof = verify_resume_identity(&jid, &jid).expect("proof");
    let resumed = store
        .steal_for_resume(&entity("acquire"), stolen, proof, &owner)
        .await
        .expect("steal for resume");
    store
        .release(&entity("missing"), &owner, resumed)
        .await
        .expect("release");
    assert_eq!(
        store
            .release_exact(&entity("missing"), &owner, resumed)
            .await
            .expect("release exact"),
        ExactReleaseOutcome::NotOwned
    );
    store.release_many(&[], &owner).await.expect("release many");

    for (operation, result) in [
        ("acquire", "ok"),
        ("acquire", "rejected"),
        ("ensure_claimed", "ok"),
        ("steal_stale", "ok"),
        ("steal_for_resume", "ok"),
        ("release", "ok"),
        ("release_exact", "rejected"),
        ("release_many", "ok"),
    ] {
        assert_eq!(
            guard.counter_sum(
                "waddle.clustering.claim.mutations",
                &[("operation", operation), ("result", result)],
            ),
            Some(1),
            "unexpected sample count for {operation}/{result}"
        );
    }
    assert_eq!(
        guard.counter_sum("waddle.clustering.fence.results", &[("result", "ok")]),
        Some(1)
    );
    assert_eq!(
        guard.counter_sum("waddle.clustering.fence.results", &[("result", "rejected")],),
        Some(1)
    );
}

struct AcquireDelegatingClaimStore {
    inner: crate::ownership::InProcessClaimStore,
}

#[async_trait]
impl crate::ownership::ClaimStore for AcquireDelegatingClaimStore {
    async fn ensure_schema(&self) -> Result<(), crate::ownership::ClaimError> {
        self.inner.ensure_schema().await
    }

    async fn acquire(
        &self,
        entity: &crate::ownership::Entity,
        me: &crate::ownership::NodeIdentity,
    ) -> Result<crate::ownership::ClaimEpoch, crate::ownership::ClaimError> {
        self.inner.acquire(entity, me).await
    }

    async fn ensure_claimed(
        &self,
        entity: &crate::ownership::Entity,
        me: &crate::ownership::NodeIdentity,
    ) -> Result<crate::ownership::ClaimEpoch, crate::ownership::ClaimError> {
        self.inner.acquire(entity, me).await
    }

    async fn steal_stale(
        &self,
        entity: &crate::ownership::Entity,
        observed: crate::ownership::ClaimEpoch,
        staleness: crate::ownership::StalePredicate,
        me: &crate::ownership::NodeIdentity,
    ) -> Result<crate::ownership::ClaimEpoch, crate::ownership::ClaimError> {
        self.inner
            .steal_stale(entity, observed, staleness, me)
            .await
    }

    async fn steal_for_resume(
        &self,
        entity: &crate::ownership::Entity,
        observed: crate::ownership::ClaimEpoch,
        witness: crate::ownership::ResumeIdentityProof,
        me: &crate::ownership::NodeIdentity,
    ) -> Result<crate::ownership::ClaimEpoch, crate::ownership::ClaimError> {
        self.inner
            .steal_for_resume(entity, observed, witness, me)
            .await
    }

    async fn current_claim(
        &self,
        entity: &crate::ownership::Entity,
    ) -> Result<Option<crate::ownership::ClaimSnapshot>, crate::ownership::ClaimError> {
        self.inner.current_claim(entity).await
    }

    async fn current_claim_after_pending_writes(
        &self,
        entity: &crate::ownership::Entity,
    ) -> Result<Option<crate::ownership::ClaimSnapshot>, crate::ownership::ClaimError> {
        self.inner.current_claim_after_pending_writes(entity).await
    }

    async fn fence(
        &self,
        entity: &crate::ownership::Entity,
        me: &crate::ownership::NodeIdentity,
        mine: crate::ownership::ClaimEpoch,
    ) -> Result<bool, crate::ownership::ClaimError> {
        self.inner.fence(entity, me, mine).await
    }

    async fn release(
        &self,
        entity: &crate::ownership::Entity,
        me: &crate::ownership::NodeIdentity,
        mine: crate::ownership::ClaimEpoch,
    ) -> Result<(), crate::ownership::ClaimError> {
        self.inner.release(entity, me, mine).await
    }

    async fn release_exact(
        &self,
        entity: &crate::ownership::Entity,
        me: &crate::ownership::NodeIdentity,
        mine: crate::ownership::ClaimEpoch,
    ) -> Result<crate::ownership::ExactReleaseOutcome, crate::ownership::ClaimError> {
        self.inner.release_exact(entity, me, mine).await
    }

    async fn release_many(
        &self,
        entities: &[crate::ownership::Entity],
        me: &crate::ownership::NodeIdentity,
    ) -> Result<(), crate::ownership::ClaimError> {
        self.inner.release_many(entities, me).await
    }
}

#[tokio::test]
async fn observed_claim_store_counts_only_the_outer_ensure_claimed_call() {
    use crate::ownership::{ClaimStore, Entity, EntityType, NodeIdentity, ObservedClaimStore};

    let guard = test_support::acquire().await;
    let store = ObservedClaimStore::new(AcquireDelegatingClaimStore {
        inner: crate::ownership::InProcessClaimStore::new(),
    });
    let entity = Entity::new(EntityType::SmSession, "nested-ensure");
    let owner = NodeIdentity::new("owner", "epoch-a");

    store
        .ensure_claimed(&entity, &owner)
        .await
        .expect("ensure claimed");

    assert_eq!(
        guard.counter_sum(
            "waddle.clustering.claim.mutations",
            &[("operation", "ensure_claimed"), ("result", "ok")]
        ),
        Some(1)
    );
    assert_eq!(
        guard.counter_sum(
            "waddle.clustering.claim.mutations",
            &[("operation", "acquire"), ("result", "ok")]
        ),
        Some(0)
    );
}

#[tokio::test]
async fn bounded_flush_exports_shutdown_tail_counter() {
    let guard = test_support::acquire().await;

    super::reliability::increment_sm_drain_timeout();

    assert!(
        super::force_flush_bounded(&guard.provider(), Duration::from_secs(1)).await,
        "in-memory meter provider must flush within the bound"
    );
    assert_eq!(guard.counter_sum("xmpp.sm.drain_timeout", &[]), Some(1));
}

#[tokio::test]
async fn counter_is_created_at_first_increment_only() {
    let guard = test_support::acquire().await;

    assert!(
        !guard
            .metric_names()
            .contains(&"waddle.telemetry.selftest.lazy".to_string()),
        "instrument must not exist before the first increment"
    );
    assert_eq!(
        guard.counter_sum("waddle.telemetry.selftest.lazy", &[]),
        None
    );

    crate::counter_add!(
        "waddle.telemetry.selftest.lazy",
        "{event}",
        "Telemetry self-test counter: created at the increment site.",
        1,
    );

    assert_eq!(
        guard.counter_sum("waddle.telemetry.selftest.lazy", &[]),
        Some(1)
    );
}

#[tokio::test]
async fn counter_carries_ucum_unit() {
    let guard = test_support::acquire().await;

    crate::counter_add!(
        "waddle.telemetry.selftest.unit",
        "{message}",
        "Telemetry self-test counter: unit lands on the instrument.",
        1,
    );

    assert_eq!(
        guard.metric_unit("waddle.telemetry.selftest.unit"),
        Some("{message}".to_string())
    );
}

#[tokio::test]
async fn counter_attributes_render_enumerated_values() {
    let guard = test_support::acquire().await;

    crate::counter_add!(
        "waddle.telemetry.selftest.kinds",
        "{message}",
        "Telemetry self-test counter: enumerated kind attribute.",
        2,
        MessageKind::MucPm,
    );
    crate::counter_add!(
        "waddle.telemetry.selftest.kinds",
        "{message}",
        "Telemetry self-test counter: enumerated kind attribute.",
        3,
        MessageKind::Dm,
    );

    assert_eq!(
        guard.counter_sum("waddle.telemetry.selftest.kinds", &[("kind", "muc_pm")]),
        Some(2)
    );
    assert_eq!(
        guard.counter_sum("waddle.telemetry.selftest.kinds", &[("kind", "dm")]),
        Some(3)
    );
    assert_eq!(
        guard.counter_sum("waddle.telemetry.selftest.kinds", &[]),
        Some(5)
    );
}

#[tokio::test]
async fn counter_supports_multiple_attributes() {
    let guard = test_support::acquire().await;

    crate::counter_add!(
        "waddle.telemetry.selftest.sweeps",
        "{sweep}",
        "Telemetry self-test counter: janitor heartbeat shape.",
        1,
        Janitor::RoomDormancy,
        SweepOutcome::Completed,
    );

    assert_eq!(
        guard.counter_sum(
            "waddle.telemetry.selftest.sweeps",
            &[("janitor", "room_dormancy"), ("outcome", "completed")]
        ),
        Some(1)
    );
    assert_eq!(
        guard.counter_sum(
            "waddle.telemetry.selftest.sweeps",
            &[("janitor", "room_dormancy"), ("outcome", "failed")]
        ),
        Some(0)
    );
}

#[tokio::test]
async fn histogram_records_samples_with_attributes() {
    let guard = test_support::acquire().await;

    crate::histogram_record!(
        "waddle.telemetry.selftest.latency",
        "ms",
        "Telemetry self-test histogram.",
        12.5,
        StanzaErrorCondition::ServiceUnavailable,
    );
    crate::histogram_record!(
        "waddle.telemetry.selftest.latency",
        "ms",
        "Telemetry self-test histogram.",
        7.25,
        StanzaErrorCondition::ServiceUnavailable,
    );

    assert_eq!(
        guard.histogram_count(
            "waddle.telemetry.selftest.latency",
            &[("condition", "service-unavailable")]
        ),
        Some(2)
    );
    assert_eq!(
        guard.metric_unit("waddle.telemetry.selftest.latency"),
        Some("ms".to_string())
    );
}

#[tokio::test]
async fn histogram_buckets_form_pins_explicit_boundaries() {
    let guard = test_support::acquire().await;

    crate::histogram_record!(
        "waddle.telemetry.selftest.seconds",
        "s",
        "Telemetry self-test histogram: second-scale buckets.",
        buckets: super::SECOND_SCALE_BUCKETS,
        0.42,
    );
    super::reliability::record_ingress_tx_duration(std::time::Duration::from_millis(250));

    for metric in ["waddle.telemetry.selftest.seconds", "ingress.tx.duration"] {
        assert_eq!(
            guard.histogram_bounds(metric),
            Some(vec![
                0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
            ]),
            "{metric} must export seconds-scale boundaries",
        );
    }
}

#[tokio::test]
async fn muc_seconds_histograms_export_seconds_scale_boundaries() {
    let guard = test_support::acquire().await;

    drop(crate::metrics::MucOccupancyHandlerTimer::start("join"));
    crate::metrics::record_muc_projection_commit_duration("occupancy", 0.036);

    for metric in [
        "waddle.muc.occupancy.handler.duration",
        "waddle.muc.projection.commit.duration",
    ] {
        assert_eq!(
            guard.histogram_bounds(metric),
            Some(vec![
                0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
            ]),
            "{metric} must export seconds-scale boundaries",
        );
    }
}

#[tokio::test]
async fn call_teardown_backlog_age_is_resolved_up_to_an_hour() {
    let guard = test_support::acquire().await;

    crate::telemetry::call::record_call_teardown_outbox_oldest_age(1800.0);

    let bounds = guard
        .histogram_bounds("waddle.call.teardown.outbox.oldest_age")
        .expect("teardown age histogram");
    assert_eq!(
        bounds.last().copied(),
        Some(3600.0),
        "a backlog older than the top boundary reads as that boundary in a quantile"
    );
}

#[tokio::test]
async fn consecutive_guards_observe_only_their_own_increments() {
    {
        let _first = test_support::acquire().await;
        crate::counter_add!(
            "waddle.telemetry.selftest.isolation",
            "{event}",
            "Telemetry self-test counter: guard isolation.",
            7,
        );
    }
    let second = test_support::acquire().await;
    // Delta temporality plus the acquire-time drain: increments made
    // under the first guard must be invisible to the second.
    assert_eq!(
        second.counter_sum("waddle.telemetry.selftest.isolation", &[]),
        None
    );
}

#[test]
fn valid_metric_names_pass_validation() {
    assert_eq!(
        validate_metric_name("waddle.sm.unacked.evicted"),
        "waddle.sm.unacked.evicted"
    );
    assert_eq!(
        validate_metric_name("waddle.janitor.sweeps"),
        "waddle.janitor.sweeps"
    );
    assert_eq!(
        validate_metric_name("waddle.push.outbox.retry_scheduled"),
        "waddle.push.outbox.retry_scheduled"
    );
    assert_eq!(
        validate_metric_name("waddle.http2.errors"),
        "waddle.http2.errors"
    );
}

#[test]
#[should_panic(expected = "dot.case")]
fn uppercase_metric_name_is_rejected() {
    let _ = validate_metric_name("waddle.SM.evicted");
}

#[test]
#[should_panic(expected = "empty segments")]
fn doubled_dot_is_rejected() {
    let _ = validate_metric_name("waddle..evicted");
}

#[test]
#[should_panic(expected = "must not end with '.'")]
fn trailing_dot_is_rejected() {
    let _ = validate_metric_name("waddle.evicted.");
}

#[test]
#[should_panic(expected = "start with a lowercase letter")]
fn segment_starting_with_digit_is_rejected() {
    let _ = validate_metric_name("waddle.2fast");
}

#[test]
#[should_panic(expected = "_total")]
fn prometheus_total_suffix_is_rejected() {
    let _ = validate_metric_name("waddle.messages_total");
}

#[tokio::test(flavor = "current_thread")]
async fn warn_events_leave_span_status_unset_error_events_mark_it() {
    // The production bridge maps ERROR-level events to span status
    // (#1428). Benign outcomes are logged at warn or below, so this
    // pins the contract that keeps `status=error` meaningful: warns
    // must never mark a span, errors must.
    let spans = test_support::acquire_spans();

    {
        let span = tracing::info_span!("benign_op");
        let _entered = span.enter();
        tracing::warn!("expected, benign outcome");
    }
    {
        let span = tracing::info_span!("failing_op");
        let _entered = span.enter();
        tracing::error!("operation failed");
    }

    assert_eq!(
        spans.status_of("benign_op"),
        Some(opentelemetry::trace::Status::Unset)
    );
    assert!(matches!(
        spans.status_of("failing_op"),
        Some(opentelemetry::trace::Status::Error { .. })
    ));
}

#[test]
fn attribute_enums_expose_stable_keys_and_values() {
    assert_eq!(MessageKind::Dm.key(), "kind");
    assert_eq!(MessageKind::MucPm.value(), "muc_pm");
    assert_eq!(Janitor::PendingDeliveryClaim.key(), "janitor");
    assert_eq!(
        Janitor::PendingDeliveryClaim.value(),
        "pending_delivery_claim"
    );
    assert_eq!(SweepOutcome::Failed.key(), "outcome");
    assert_eq!(SweepOutcome::Failed.value(), "failed");
    assert_eq!(StanzaErrorCondition::PolicyViolation.key(), "condition");
    assert_eq!(
        StanzaErrorCondition::PolicyViolation.value(),
        "policy-violation"
    );
    assert_eq!(SessionInitFailureReason::BlocklistLoad.key(), "reason");
    assert_eq!(
        SessionInitFailureReason::BlocklistLoad.value(),
        "blocklist_load"
    );
    assert_eq!(
        SessionInitFailureReason::AuthoritativeRegistration.value(),
        "authoritative_registration"
    );
    assert_eq!(CallControlRateLimitedSurface::Turn.key(), "surface");
    assert_eq!(
        CallControlRateLimitedSurface::MujiAction.value(),
        "muji_action"
    );
}

#[tokio::test]
async fn classified_outbox_transitions_export_only_allowlisted_reasons() {
    use super::attributes::{PushDisposition, PushFailureClass, PushRetryReason};
    let guard = test_support::acquire().await;
    for reason in PushRetryReason::ALL {
        super::reliability::increment_push_outbox_retry_scheduled(reason);
        super::reliability::increment_push_disposition(
            reason,
            PushFailureClass::PreSend,
            PushDisposition::DeadLetter,
        );
    }
    for reason in PushRetryReason::ALL {
        assert_eq!(
            guard.counter_sum(
                "xmpp.push.outbox_retry_scheduled",
                &[("reason", reason.as_str())]
            ),
            Some(1)
        );
        assert_eq!(
            guard.counter_sum("xmpp.push.failure_reason", &[("reason", reason.as_str())]),
            Some(1)
        );
    }
    assert_eq!(
        guard.counter_sum("xmpp.push.failure_class", &[("failure_class", "pre_send")]),
        Some(17)
    );
    assert_eq!(
        guard.counter_sum("xmpp.push.disposition", &[("disposition", "dead_letter")]),
        Some(17)
    );
    for (metric, key) in [
        ("xmpp.push.disposition", "disposition"),
        ("xmpp.push.failure_class", "failure_class"),
        ("xmpp.push.failure_reason", "reason"),
    ] {
        for (_, attributes) in guard.counter_samples(metric).expect("exported samples") {
            assert_eq!(attributes.len(), 1, "bounded independent metric dimension");
            assert_eq!(attributes[0].0, key);
        }
    }
}

#[tokio::test]
async fn capacity_backpressure_exports_separately_from_accepted_work() {
    use super::attributes::{PushDisposition, PushFailureClass, PushRetryReason};
    let guard = test_support::acquire().await;
    super::reliability::increment_push_disposition(
        PushRetryReason::Capacity,
        PushFailureClass::PreSend,
        PushDisposition::Backpressure,
    );
    assert_eq!(
        guard.counter_sum("xmpp.push.disposition", &[("disposition", "backpressure")]),
        Some(1)
    );
    assert_eq!(
        guard
            .counter_sum("xmpp.push.disposition", &[("disposition", "dead_letter")])
            .unwrap_or(0),
        0
    );
    assert_eq!(
        guard.counter_sum("xmpp.push.failure_reason", &[("reason", "capacity")]),
        Some(1)
    );
}

/// #1585: viewer and publisher load are separate series, and a tenant with
/// neither still publishes both at zero.
#[tokio::test]
async fn active_participants_are_split_by_media_access() {
    use super::attributes::TenantLabel;
    use super::call::{increment_sfu_token_minted, record_active_calls, ActiveParticipants};
    use waddle_sfu::MediaAccess;

    let metrics = test_support::acquire().await;
    let sample = |publishers, viewers| {
        let mut samples = metrics
            .gauge_samples("waddle.call.participants.active")
            .expect("participant samples");
        samples.sort();
        let series = |value, access: &str| {
            (
                value,
                vec![
                    ("media_access".to_string(), access.to_string()),
                    ("tenant".to_string(), "unknown".to_string()),
                ],
            )
        };
        let mut expected = vec![series(publishers, "publisher"), series(viewers, "viewer")];
        expected.sort();
        assert_eq!(samples, expected);
    };

    record_active_calls(
        TenantLabel::UNKNOWN,
        1,
        ActiveParticipants {
            publishers: 2,
            viewers: 40,
        },
    );
    sample(2, 40);
    // A viewer was granted voice, then everyone left.
    record_active_calls(
        TenantLabel::UNKNOWN,
        1,
        ActiveParticipants {
            publishers: 3,
            viewers: 39,
        },
    );
    sample(3, 39);
    record_active_calls(TenantLabel::UNKNOWN, 0, ActiveParticipants::default());
    sample(0, 0);
    assert_eq!(
        metrics.gauge_samples("waddle.call.rooms.active"),
        Some(vec![(0, vec![("tenant".into(), "unknown".into())])])
    );

    increment_sfu_token_minted(MediaAccess::Viewer);
    increment_sfu_token_minted(MediaAccess::Viewer);
    increment_sfu_token_minted(MediaAccess::Publisher);
    let minted =
        |access| metrics.counter_sum("waddle.call.sfu_token.minted", &[("media_access", access)]);
    assert_eq!(minted("viewer"), Some(2));
    assert_eq!(minted("publisher"), Some(1));
}
