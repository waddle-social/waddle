//! Pre-authentication limits on LiveKit webhook deliveries (#1556): a flood
//! from outside the cluster is refused cheaply and never throttles the
//! deliveries the shared SFU sends straight to the in-cluster Service.
#![cfg(feature = "test-support")]

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode};
use axum::routing::post;
use axum::Router;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use sha2::{Digest, Sha256};
use tokio::sync::Notify;
use tower::ServiceExt;
use waddle_server::call_binding::ProviderDescriptor;
use waddle_server::server::tenancy_bootstrap::TenantManifestSpec;
use waddle_server::test_support::{
    guard_with_livekit_webhook_ingress, livekit_webhook_router, livekit_webhook_router_with_limits,
    register_livekit_webhook_counters, websocket_state, websocket_state_with_durable_calls,
    BudgetLimits, OutsideLimits, SourceLimits, WebhookAdmission, WebhookIngress,
    WebhookIngressLimits, WebhookRefusal,
};
use waddle_sfu::{
    AdminCallSite, ApiKey, ApiSecret, CallId, ListedRoom, LiveKitAdmin, LiveKitSfu, RoomOccupancy,
    SfuConfig, SfuError, TenantSfu, TurnHost, TurnSharedSecret, WebsocketUrl,
};
use waddle_xmpp::telemetry::test_support;

const WEBHOOK_EVENTS: &str = "waddle.call.webhook.events";

/// Limits whose source allowance never refills within a test.
fn limits(source_burst: u32, outside_per_second: usize) -> WebhookIngressLimits {
    WebhookIngressLimits {
        source: SourceLimits {
            burst: source_burst,
            refill: Duration::from_secs(3600),
            max_sources: 64,
        },
        outside: OutsideLimits {
            budget: BudgetLimits {
                per_second: outside_per_second,
                concurrent: 8,
            },
            ..WebhookIngressLimits::PRODUCTION.outside
        },
        ..WebhookIngressLimits::PRODUCTION
    }
}

async fn router(limits: WebhookIngressLimits) -> Router {
    livekit_webhook_router_with_limits(websocket_state().await, limits)
}

/// A compact JWT naming an issuer, signed by nobody. It passes the header
/// shape check, so the handler must look its issuer up to answer.
fn unsigned_token() -> String {
    let segment = |json: &str| URL_SAFE_NO_PAD.encode(json);
    format!(
        "Bearer {}.{}.c2ln",
        segment(r#"{"alg":"HS256","typ":"JWT"}"#),
        segment(r#"{"iss":"nobody"}"#)
    )
}

/// A body that fails the test if anything reads it.
fn unread_body() -> Body {
    Body::from_stream(futures::stream::poll_fn(
        |_| -> std::task::Poll<Option<Result<Vec<u8>, std::io::Error>>> {
            panic!("a refused delivery's body must not be read")
        },
    ))
}

fn delivery(forwarded_for: &[&str], authorization: Option<&str>, body: Body) -> Request<Body> {
    let mut request = Request::builder()
        .method("POST")
        .uri("/api/v1/livekit/webhook");
    for value in forwarded_for {
        request = request.header("x-forwarded-for", *value);
    }
    if let Some(authorization) = authorization {
        request = request.header("authorization", authorization);
    }
    request.body(body).expect("fixture request")
}

async fn status(app: &Router, forwarded_for: &[&str]) -> StatusCode {
    let token = unsigned_token();
    app.clone()
        .oneshot(delivery(forwarded_for, Some(&token), Body::empty()))
        .await
        .expect("webhook response")
        .status()
}

fn forwarded(value: &'static str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert("x-forwarded-for", HeaderValue::from_static(value));
    headers.insert("authorization", HeaderValue::from_static("Bearer a.b.c"));
    headers
}

fn count(metrics: &test_support::MetricsTestGuard, outcome: &str) -> u64 {
    metrics
        .counter_sum(WEBHOOK_EVENTS, &[("outcome", outcome)])
        .unwrap_or(0)
}

#[tokio::test]
async fn an_outside_flood_is_refused_before_any_authentication_work() {
    let metrics = test_support::acquire().await;
    let app = router(limits(3, 100)).await;
    let source = ["203.0.113.7"];

    // What an admitted delivery gets: the handler answers for its issuer.
    let reached_handler = status(&app, &source).await;
    assert_ne!(reached_handler, StatusCode::TOO_MANY_REQUESTS);
    for _ in 0..2 {
        assert_eq!(status(&app, &source).await, reached_handler);
    }
    assert_eq!(count(&metrics, "rate_limited"), 0);
    let retryable_before = count(&metrics, "retryable_failure");

    // Past the allowance nothing is inspected: not the body, and not the
    // authorization header, whether it is well-formed, malformed or absent.
    let token = unsigned_token();
    for authorization in [Some(token.as_str()), Some("malformed"), None] {
        let reply = app
            .clone()
            .oneshot(delivery(&source, authorization, unread_body()))
            .await
            .expect("webhook response");
        assert_eq!(reply.status(), StatusCode::TOO_MANY_REQUESTS);
    }
    assert_eq!(count(&metrics, "rate_limited"), 3);
    assert_eq!(
        metrics.counter_sum(
            WEBHOOK_EVENTS,
            &[
                ("outcome", "rate_limited"),
                ("tenant", "unknown"),
                ("sfu", "unknown"),
                ("event", "unknown"),
            ]
        ),
        Some(3),
        "a refusal carries no label taken from the unauthenticated request"
    );
    assert_eq!(
        count(&metrics, "retryable_failure"),
        retryable_before,
        "an outside refusal is not counted as a retryable processing failure"
    );
}

#[tokio::test]
async fn in_cluster_deliveries_are_not_throttled_by_an_outside_flood() {
    let _metrics = test_support::acquire().await;

    // A source past its allowance, which never refills here.
    let app = router(limits(1, 1000)).await;
    let reached_handler = status(&app, &[]).await;
    assert_ne!(reached_handler, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(status(&app, &["203.0.113.7"]).await, reached_handler);
    for _ in 0..50 {
        assert_eq!(
            status(&app, &["203.0.113.7"]).await,
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(status(&app, &[]).await, reached_handler);
    }

    // The outside budget spent, whatever the clock does: it admits nothing.
    let app = router(limits(100, 0)).await;
    for last_octet in 1..50 {
        let source = format!("203.0.113.{last_octet}");
        assert_eq!(
            status(&app, &[source.as_str()]).await,
            StatusCode::TOO_MANY_REQUESTS,
            "the outside budget is spent"
        );
        assert_eq!(status(&app, &[]).await, reached_handler);
    }
}

#[test]
fn the_outside_budget_and_the_in_cluster_budget_are_spent_separately() {
    let ingress = WebhookIngress::new(WebhookIngressLimits {
        in_cluster: BudgetLimits {
            per_second: 3,
            concurrent: 32,
        },
        ..limits(1, 2)
    });
    let in_cluster = {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", HeaderValue::from_static("Bearer a.b.c"));
        headers
    };
    let start = Instant::now() + Duration::from_secs(5);

    // Two outside deliveries a second, however many sources send them.
    let outside = ["203.0.113.1", "203.0.113.2", "203.0.113.3", "203.0.113.4"]
        .map(|source| ingress.admit_at(&forwarded(source), start).err());
    assert_eq!(
        outside,
        [
            None,
            None,
            Some(WebhookRefusal::OutsideBudgetSpent),
            Some(WebhookRefusal::OutsideBudgetSpent)
        ]
    );
    // The in-cluster budget is untouched by them, and the reverse.
    let admitted = [(); 5].map(|()| ingress.admit_at(&in_cluster, start).map(drop));
    assert_eq!(
        admitted,
        [
            Ok(()),
            Ok(()),
            Ok(()),
            Err(WebhookRefusal::InClusterBudgetSpent),
            Err(WebhookRefusal::InClusterBudgetSpent)
        ]
    );
    let next_second = start + Duration::from_secs(1);
    assert!(ingress
        .admit_at(&forwarded("203.0.113.5"), next_second)
        .is_ok());
}

#[tokio::test]
async fn each_outside_source_has_its_own_allowance() {
    let _metrics = test_support::acquire().await;
    let app = router(limits(2, 1000)).await;
    let reached_handler = status(&app, &[]).await;

    for source in ["203.0.113.7", "203.0.113.8", "2001:db8:1:1::1"] {
        for _ in 0..2 {
            assert_eq!(status(&app, &[source]).await, reached_handler);
        }
        assert_eq!(status(&app, &[source]).await, StatusCode::TOO_MANY_REQUESTS);
    }

    // The source is the element the gateway appended. Nothing the sender
    // wrote before it, in the same header or an earlier one, earns a fresh
    // allowance or borrows another source's.
    for spoofed in [
        &["198.51.100.1, 203.0.113.7"][..],
        &["198.51.100.2,203.0.113.7"],
        &["198.51.100.3", "203.0.113.7"],
        &["203.0.113.99", "unknown, 203.0.113.7"],
    ] {
        assert_eq!(status(&app, spoofed).await, StatusCode::TOO_MANY_REQUESTS);
    }
    // Bytes that are not text in what the sender wrote do not hide the
    // address the gateway appended after them.
    let mut obscured = delivery(&[], Some(&unsigned_token()), Body::empty());
    obscured.headers_mut().insert(
        "x-forwarded-for",
        HeaderValue::from_bytes(b"\x80\xff, 203.0.113.7").expect("obs-text header value"),
    );
    assert_eq!(
        app.clone().oneshot(obscured).await.expect("reply").status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    // Every address in one IPv6 /64 is the same sender.
    assert_eq!(
        status(&app, &["2001:db8:1:1:ffff::2"]).await,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(status(&app, &["2001:db8:1:2::1"]).await, reached_handler);
    // The IPv4-mapped form of a source is that source.
    assert_eq!(
        status(&app, &["::ffff:203.0.113.8"]).await,
        StatusCode::TOO_MANY_REQUESTS
    );

    // Forwarded deliveries with no usable address share one allowance and
    // are never treated as in-cluster.
    for _ in 0..2 {
        assert_eq!(status(&app, &["unknown"]).await, reached_handler);
    }
    for unattributed in ["", "not-an-address", "203.0.113.50, _hidden"] {
        assert_eq!(
            status(&app, &[unattributed]).await,
            StatusCode::TOO_MANY_REQUESTS
        );
    }
}

/// LiveKit v1.13.11 attempts a delivery five times, waiting 1, 2, 4 and 8
/// seconds between attempts, with one delivery in flight per room.
const LIVEKIT_ATTEMPTS_AT_SECONDS: [u64; 5] = [0, 1, 3, 7, 15];

/// This and the five-SFU case below are about the limits on *starting* a
/// delivery. They leave out the wait for one of the 32 slots, which depends
/// on how long the server takes to apply a delivery.
#[test]
fn a_dedicated_sfu_recovering_every_room_at_once_loses_no_delivery() {
    let ingress = WebhookIngress::new(WebhookIngressLimits::PRODUCTION);
    let headers = forwarded("203.0.113.7");
    let start = Instant::now();

    let mut waiting_rooms = 450;
    for seconds in LIVEKIT_ATTEMPTS_AT_SECONDS {
        let now = start + Duration::from_secs(seconds);
        waiting_rooms -= (0..waiting_rooms)
            .filter(|_| ingress.admit_at(&headers, now).is_ok())
            .count();
    }
    assert_eq!(
        waiting_rooms, 0,
        "a room's delivery was refused on all five attempts"
    );
}

#[test]
fn several_dedicated_sfus_deliver_at_their_sustained_rate_together() {
    let ingress = WebhookIngress::new(WebhookIngressLimits::PRODUCTION);
    let sources = [
        "203.0.113.1",
        "203.0.113.2",
        "203.0.113.3",
        "203.0.113.4",
        "203.0.113.5",
    ]
    .map(forwarded);
    let start = Instant::now();

    // Fifty deliveries a second from each of five sources, for a minute.
    for tick in 0..(50 * 60) {
        let now = start + Duration::from_millis(20) * tick;
        for headers in &sources {
            assert!(
                ingress.admit_at(headers, now).is_ok(),
                "a delivery at the sustained rate was refused at tick {tick}"
            );
        }
    }
}

#[test]
fn a_source_over_its_rate_is_refused_and_recovers() {
    let ingress = WebhookIngress::new(WebhookIngressLimits::PRODUCTION);
    let headers = forwarded("203.0.113.7");
    let start = Instant::now();

    let admitted = (0..1000)
        .filter(|_| ingress.admit_at(&headers, start).is_ok())
        .count();
    assert_eq!(admitted, 100);
    assert_eq!(
        ingress.admit_at(&headers, start).err(),
        Some(WebhookRefusal::SourceRateLimited)
    );
    assert!(matches!(
        ingress.admit_at(&forwarded("203.0.113.8"), start),
        Ok(WebhookAdmission::Outside)
    ));
    // One second later it has earned fifty more, and no more than that.
    let later = start + Duration::from_secs(1);
    let admitted = (0..1000)
        .filter(|_| ingress.admit_at(&headers, later).is_ok())
        .count();
    assert_eq!(admitted, 50);
}

#[test]
fn five_dedicated_sfus_recovering_a_hundred_rooms_each_lose_no_delivery() {
    let ingress = WebhookIngress::new(WebhookIngressLimits::PRODUCTION);
    let mut waiting_rooms = [
        "203.0.113.1",
        "203.0.113.2",
        "203.0.113.3",
        "203.0.113.4",
        "203.0.113.5",
    ]
    .map(|source| (forwarded(source), 100));
    let start = Instant::now();

    for seconds in LIVEKIT_ATTEMPTS_AT_SECONDS {
        let now = start + Duration::from_secs(seconds);
        for (headers, waiting) in &mut waiting_rooms {
            *waiting -= (0..*waiting)
                .filter(|_| ingress.admit_at(headers, now).is_ok())
                .count();
        }
    }
    assert_eq!(waiting_rooms.map(|(_, waiting)| waiting), [0; 5]);
}

#[test]
fn outside_source_state_is_bounded() {
    let max_sources = 8;
    let ingress = WebhookIngress::new(WebhookIngressLimits {
        source: SourceLimits {
            burst: 2,
            refill: Duration::from_secs(10),
            max_sources,
        },
        ..WebhookIngressLimits::PRODUCTION
    });
    let source = |index: u32| {
        let mut headers = HeaderMap::new();
        let address = std::net::Ipv4Addr::from(0xCB00_7100 + index).to_string();
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_str(&address).expect("address header"),
        );
        headers.insert("authorization", HeaderValue::from_static("Bearer a.b.c"));
        headers
    };
    let start = Instant::now();

    // However many sources appear, only `max_sources` are remembered.
    for index in 0..100_000 {
        let _ = ingress.admit_at(&source(index), start);
        assert!(ingress.tracked_sources() <= max_sources);
    }

    // A remembered source is still held to its allowance.
    let later = start + Duration::from_secs(2);
    let admitted = (0..10)
        .filter(|_| ingress.admit_at(&source(0), later).is_ok())
        .count();
    assert_eq!(admitted, 1, "one of its two was spent at the start");

    // A source the full table has no room for is not locked out: it is held
    // to the outside budget alone, here 256 a second.
    let admitted = (0..1000)
        .filter(|_| ingress.admit_at(&source(500_000), later).is_ok())
        .count();
    assert!(admitted > 2, "an untracked source was refused");
    assert!(admitted <= 256);
    assert_eq!(
        ingress.admit_at(&source(500_000), later).err(),
        Some(WebhookRefusal::OutsideBudgetSpent)
    );

    // Once remembered sources have earned their allowance back they are
    // forgotten, and new sources take their place.
    let much_later = start + Duration::from_secs(60);
    for index in 200_000..200_008 {
        assert!(ingress.admit_at(&source(index), much_later).is_ok());
    }
    assert_eq!(ingress.tracked_sources(), max_sources);
    let admitted = (0..10)
        .filter(|_| ingress.admit_at(&source(200_000), much_later).is_ok())
        .count();
    assert_eq!(admitted, 1, "a newly remembered source has an allowance");
}

#[test]
fn a_table_full_of_spent_sources_still_tracks_a_new_one() {
    let ingress = WebhookIngress::new(WebhookIngressLimits {
        source: SourceLimits {
            burst: 2,
            refill: Duration::from_millis(20),
            max_sources: 64,
        },
        ..WebhookIngressLimits::PRODUCTION
    });
    let source = |last_octet: u8| {
        let mut headers = HeaderMap::new();
        let address = format!("203.0.113.{last_octet}");
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_str(&address).expect("address header"),
        );
        headers.insert("authorization", HeaderValue::from_static("Bearer a.b.c"));
        headers
    };
    let start = Instant::now();

    // Sixty-five one-shot sources: sixty-four fill the table, and the last
    // finds it full of sources that are all still spending.
    for last_octet in 1..=65 {
        assert!(ingress.admit_at(&source(last_octet), start).is_ok());
    }
    // Half a second later every one of them has its allowance back. Sources
    // arriving now are tracked and held to their own allowance.
    let later = start + Duration::from_millis(500);
    for last_octet in 100..108 {
        let refusals: Vec<_> = (0..4)
            .filter_map(|_| ingress.admit_at(&source(last_octet), later).err())
            .collect();
        assert_eq!(
            refusals,
            [WebhookRefusal::SourceRateLimited; 2],
            "source {last_octet} was not held to its allowance of two"
        );
    }
}

#[test]
fn a_stale_full_table_holds_a_new_source_to_its_allowance() {
    let limits = WebhookIngressLimits::PRODUCTION;
    let ingress = WebhookIngress::new(limits);
    let source = |address: &str| {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_str(address).expect("address header"),
        );
        headers.insert("authorization", HeaderValue::from_static("Bearer a.b.c"));
        headers
    };
    let start = Instant::now();

    // One request each from as many sources as the table holds, then one
    // more just after: the sweep it triggers finds every source still
    // spending and evicts none.
    for index in 0..limits.source.max_sources {
        let address = format!("2001:db8:{:x}::1", index + 1);
        let _ = ingress.admit_at(&source(&address), start);
    }
    let _ = ingress.admit_at(&source("198.51.100.1"), start + Duration::from_millis(1));
    assert_eq!(ingress.tracked_sources(), limits.source.max_sources);

    // An hour later every one of them has its allowance back. A new source
    // sending far more than its burst at once is held to that burst.
    let later = start + Duration::from_secs(3600);
    let attacker = source("203.0.113.66");
    let refused = (0..255)
        .filter(|_| {
            ingress.admit_at(&attacker, later).err() == Some(WebhookRefusal::SourceRateLimited)
        })
        .count();
    let burst = usize::try_from(limits.source.burst).expect("burst fits usize");
    assert_eq!(refused, 255 - burst);
    assert_eq!(ingress.tracked_sources(), 1);
}

#[tokio::test]
async fn an_outside_burst_waits_briefly_for_a_delivery_in_progress() {
    let one_slot = |slot_wait| {
        Arc::new(WebhookIngress::new(WebhookIngressLimits {
            outside: OutsideLimits {
                budget: BudgetLimits {
                    per_second: 100,
                    concurrent: 1,
                },
                slot_wait,
                ..WebhookIngressLimits::PRODUCTION.outside
            },
            ..WebhookIngressLimits::PRODUCTION
        }))
    };

    let ingress = one_slot(Duration::from_secs(30));
    let in_progress = ingress.outside_slot().await.expect("free slot");
    let queued = tokio::spawn({
        let ingress = Arc::clone(&ingress);
        async move { ingress.outside_slot().await.map(|_| ()) }
    });
    tokio::task::yield_now().await;
    assert!(!queued.is_finished(), "the second delivery must queue");
    drop(in_progress);
    assert_eq!(queued.await.expect("queued delivery"), Ok(()));

    let ingress = one_slot(Duration::from_millis(10));
    let _in_progress = ingress.outside_slot().await.expect("free slot");
    assert_eq!(
        ingress.outside_slot().await.map(|_| ()),
        Err(WebhookRefusal::OutsideBudgetSpent)
    );
}

/// An admission in front of a handler that stays in progress until released.
fn held_handler(limits: WebhookIngressLimits) -> (Router, Arc<Notify>, Arc<Notify>) {
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let handler = {
        let (entered, release) = (Arc::clone(&entered), Arc::clone(&release));
        move || {
            let (entered, release) = (Arc::clone(&entered), Arc::clone(&release));
            async move {
                // Wait for the release before saying so, so a release that
                // follows the entry is never missed.
                let mut released = std::pin::pin!(release.notified());
                released.as_mut().enable();
                entered.notify_one();
                released.await;
                StatusCode::OK
            }
        }
    };
    let app = guard_with_livekit_webhook_ingress(Router::new().route("/", post(handler)), limits);
    (app, entered, release)
}

fn held_delivery(forwarded_for: &[&str]) -> Request<Body> {
    let mut request = delivery(forwarded_for, Some("Bearer a.b.c"), Body::empty());
    *request.uri_mut() = "/".parse().expect("fixture path");
    request
}

fn one_outside_slot(slot_wait: Duration) -> WebhookIngressLimits {
    WebhookIngressLimits {
        outside: OutsideLimits {
            budget: BudgetLimits {
                per_second: 100,
                concurrent: 1,
            },
            slot_wait,
            ..WebhookIngressLimits::PRODUCTION.outside
        },
        ..WebhookIngressLimits::PRODUCTION
    }
}

#[tokio::test]
async fn an_outside_delivery_holds_its_slot_while_the_handler_runs() {
    let metrics = test_support::acquire().await;
    let (app, entered, release) = held_handler(one_outside_slot(Duration::from_millis(50)));

    let in_progress = tokio::spawn(app.clone().oneshot(held_delivery(&["203.0.113.7"])));
    entered.notified().await;

    // The only outside slot is taken for as long as the handler runs, so the
    // next outside delivery is refused once it has waited.
    let reply = app
        .clone()
        .oneshot(held_delivery(&["203.0.113.8"]))
        .await
        .expect("reply");
    assert_eq!(reply.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(count(&metrics, "rate_limited"), 1);
    assert!(!in_progress.is_finished());

    // An in-cluster delivery does not need an outside slot.
    let in_cluster = tokio::spawn(app.clone().oneshot(held_delivery(&[])));
    entered.notified().await;

    release.notify_waiters();
    for delivery in [in_progress, in_cluster] {
        let reply = delivery.await.expect("delivery").expect("reply");
        assert_eq!(reply.status(), StatusCode::OK);
    }

    // With the slot free again an outside delivery is admitted.
    let next = tokio::spawn(app.clone().oneshot(held_delivery(&["203.0.113.8"])));
    entered.notified().await;
    release.notify_waiters();
    assert_eq!(
        next.await.expect("delivery").expect("reply").status(),
        StatusCode::OK
    );
    assert_eq!(count(&metrics, "rate_limited"), 1);
}

#[tokio::test]
async fn an_outside_delivery_queues_for_a_slot_about_to_come_free() {
    let _metrics = test_support::acquire().await;
    let (app, entered, release) = held_handler(one_outside_slot(Duration::from_secs(30)));

    let first = tokio::spawn(app.clone().oneshot(held_delivery(&["203.0.113.7"])));
    entered.notified().await;
    let second = tokio::spawn(app.clone().oneshot(held_delivery(&["203.0.113.8"])));
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert!(!second.is_finished(), "the second delivery must queue");

    release.notify_waiters();
    assert_eq!(
        first.await.expect("delivery").expect("reply").status(),
        StatusCode::OK
    );
    entered.notified().await;
    release.notify_waiters();
    assert_eq!(
        second.await.expect("delivery").expect("reply").status(),
        StatusCode::OK
    );
}

fn tight_body_limits() -> WebhookIngressLimits {
    WebhookIngressLimits {
        outside: OutsideLimits {
            budget: BudgetLimits {
                per_second: 100,
                concurrent: 1,
            },
            slot_wait: Duration::from_millis(10),
            body_timeout: Duration::from_millis(300),
            body_bytes: 16,
        },
        ..WebhookIngressLimits::PRODUCTION
    }
}

#[tokio::test]
async fn a_slow_outside_body_holds_no_slot_and_can_be_retried() {
    let metrics = test_support::acquire().await;
    let app = router(tight_body_limits()).await;
    let source = ["203.0.113.7"];
    let token = unsigned_token();
    let reached_handler = status(&app, &source).await;
    let signature_failed = count(&metrics, "signature_failed");

    // A body that never arrives.
    let stalled = tokio::spawn(app.clone().oneshot(delivery(
        &source,
        Some(&token),
        Body::from_stream(futures::stream::pending::<Result<Vec<u8>, std::io::Error>>()),
    )));
    tokio::task::yield_now().await;
    assert!(!stalled.is_finished());

    // It does not hold the one outside slot: others are processed meanwhile.
    for _ in 0..5 {
        assert_eq!(status(&app, &source).await, reached_handler);
    }
    assert_eq!(count(&metrics, "rate_limited"), 0);

    // LiveKit retries a 429 and nothing else below 500, so an honest SFU
    // whose body stalled gets its four further attempts.
    let reply = stalled.await.expect("stalled delivery").expect("reply");
    assert_eq!(reply.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(count(&metrics, "rate_limited"), 1);
    assert_eq!(
        count(&metrics, "signature_failed"),
        signature_failed,
        "a slow body is not a signature failure"
    );
}

#[tokio::test]
async fn an_oversized_or_broken_outside_body_is_not_a_signature_failure() {
    let metrics = test_support::acquire().await;
    let app = router(tight_body_limits()).await;
    let source = ["203.0.113.7"];
    let token = unsigned_token();
    let reached_handler = status(&app, &source).await;
    let before = ["signature_failed", "decode_failed", "retryable_failure"]
        .map(|outcome| count(&metrics, outcome));

    // Too large: a retry cannot help, and the body was never decoded.
    let reply = app
        .clone()
        .oneshot(delivery(&source, Some(&token), Body::from(vec![b'x'; 17])))
        .await
        .expect("reply");
    assert_eq!(reply.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let after_oversized = ["signature_failed", "decode_failed", "retryable_failure"]
        .map(|outcome| count(&metrics, outcome));
    assert_eq!(after_oversized, [before[0], before[1] + 1, before[2]]);

    // The same when it arrives in pieces that each fit.
    let pieces = futures::stream::iter([vec![b'x'; 9], vec![b'x'; 8]].map(Ok::<_, std::io::Error>));
    let reply = app
        .clone()
        .oneshot(delivery(&source, Some(&token), Body::from_stream(pieces)))
        .await
        .expect("reply");
    assert_eq!(reply.status(), StatusCode::PAYLOAD_TOO_LARGE);

    // A connection that breaks mid-body is not an oversized body, and the
    // sender may try again.
    let broken = futures::stream::iter([
        Ok(vec![b'x'; 4]),
        Err(std::io::Error::other("connection reset")),
    ]);
    let reply = app
        .clone()
        .oneshot(delivery(&source, Some(&token), Body::from_stream(broken)))
        .await
        .expect("reply");
    assert_eq!(reply.status(), StatusCode::SERVICE_UNAVAILABLE);
    let after_broken = ["signature_failed", "decode_failed", "retryable_failure"]
        .map(|outcome| count(&metrics, outcome));
    assert_eq!(after_broken, [before[0], before[1] + 2, before[2] + 1]);
    assert_eq!(count(&metrics, "rate_limited"), 0);

    // A body of exactly the limit is read, and an oversized one sent
    // straight to the Service is the handler's to judge.
    for (forwarded_for, bytes) in [(&source[..], 16), (&[][..], 17)] {
        let reply = app
            .clone()
            .oneshot(delivery(
                forwarded_for,
                Some(&token),
                Body::from(vec![b'x'; bytes]),
            ))
            .await
            .expect("reply");
        assert_eq!(reply.status(), reached_handler);
    }
}

const KEY: &str = "outside-webhook-key";
const SECRET: &str = "outside-webhook-secret-of-at-least-32-bytes";

type AdminFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, SfuError>> + Send + 'a>>;

struct EmptyAdmin;

impl LiveKitAdmin for EmptyAdmin {
    fn list_rooms(&self, _site: AdminCallSite) -> AdminFuture<'_, Vec<ListedRoom>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    accept_admin_mutations!();

    fn room_publications<'a>(
        &'a self,
        _: AdminCallSite,
        _: &'a CallId,
    ) -> AdminFuture<'a, Vec<waddle_sfu::ParticipantPublications>> {
        panic!("unexpected call publication listing")
    }

    fn mute_published_track<'a>(
        &'a self,
        _: AdminCallSite,
        _: &'a CallId,
        _: &'a waddle_sfu::Identity,
        _: &'a waddle_sfu::TrackSid,
    ) -> AdminFuture<'a, waddle_sfu::TrackMuteOutcome> {
        panic!("unexpected track mute")
    }

    fn room_occupancy<'a>(
        &'a self,
        _site: AdminCallSite,
        _: &'a CallId,
    ) -> AdminFuture<'a, RoomOccupancy> {
        Box::pin(async {
            Ok(RoomOccupancy {
                waddle: Vec::new(),
                foreign: 0,
            })
        })
    }
}

/// The re-buffered body of an outside delivery is the body LiveKit signed.
#[tokio::test]
async fn a_signed_delivery_through_the_gateway_is_verified_and_accepted() {
    let metrics = test_support::acquire().await;
    let secret = ApiSecret::from_text(SECRET).expect("secret");
    let config = SfuConfig {
        api_key: ApiKey::new(KEY),
        api_secret: secret.clone(),
        webhook_api_key: None,
        webhook_secret: secret,
        ws_url: WebsocketUrl::try_new("wss://outside.test/".parse().expect("URL"))
            .expect("endpoint"),
        turn_host: TurnHost::new("turn.example.test"),
        turn_tls_port: 443,
        turn_udp_port: 3478,
        turn_shared_secret: TurnSharedSecret::from_text("test-only-turn"),
        token_ttl: chrono::Duration::seconds(60),
        turn_ttl: chrono::Duration::seconds(60),
    };
    let descriptor =
        ProviderDescriptor::shared(config.ws_url.clone(), &config.api_key).expect("descriptor");
    let sfu = Arc::new(LiveKitSfu::with_admin(config, Arc::new(EmptyAdmin)));
    let manifest: TenantManifestSpec = serde_json::from_value(serde_json::json!({
        "tenantId": "example.com", "admins": [], "hostnames": ["example.com"], "calls": {"enabled": true}
    }))
    .expect("manifest");
    let (state, _database, _manager) = websocket_state_with_durable_calls(
        descriptor,
        Arc::new(TenantSfu::new(sfu)),
        &manifest,
        None,
    )
    .await;
    let app = livekit_webhook_router_with_limits(state, WebhookIngressLimits::PRODUCTION);

    let body = serde_json::json!({
        "event": "participant_joined", "id": "EV_outside_probe",
        "room": {"name": "waddle-probe-~55fb2d186c2c4491b60d8b497f5a9c8a", "sid": "RM_probe"},
        "participant": {"identity": "caption-agent", "sid": "PA_probe", "kind": "AGENT"}
    })
    .to_string();
    let token = |signed_body: &str| {
        let claims = serde_json::json!({
            "sha256": STANDARD.encode(Sha256::digest(signed_body.as_bytes())),
            "exp": (chrono::Utc::now() + chrono::Duration::seconds(60)).timestamp(),
            "iat": chrono::Utc::now().timestamp(),
            "iss": KEY,
        });
        let token = jsonwebtoken::encode(
            &jsonwebtoken::Header::default(),
            &claims,
            &jsonwebtoken::EncodingKey::from_secret(SECRET.as_bytes()),
        )
        .expect("sign fixture event");
        format!("Bearer {token}")
    };

    for forwarded_for in [&["203.0.113.7"][..], &[]] {
        let reply = app
            .clone()
            .oneshot(delivery(
                forwarded_for,
                Some(&token(&body)),
                Body::from(body.clone()),
            ))
            .await
            .expect("reply");
        assert_eq!(reply.status(), StatusCode::OK, "{forwarded_for:?}");
    }
    assert_eq!(count(&metrics, "probe_room"), 2);

    // A body that is not the one signed is still caught behind the gateway.
    let reply = app
        .clone()
        .oneshot(delivery(
            &["203.0.113.7"],
            Some(&token("another body")),
            Body::from(body.clone()),
        ))
        .await
        .expect("reply");
    assert_eq!(reply.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_fresh_pod_exports_the_rate_limited_series_at_zero() {
    let metrics = test_support::acquire().await;
    register_livekit_webhook_counters();
    let expected = [
        ("event", "unknown"),
        ("outcome", "rate_limited"),
        ("sfu", "unknown"),
        ("tenant", "unknown"),
    ]
    .map(|(key, value)| (key.to_owned(), value.to_owned()));
    let samples = metrics
        .counter_samples(WEBHOOK_EVENTS)
        .expect("webhook counter exported");
    assert!(
        samples.contains(&(0, expected.to_vec())),
        "no zero rate_limited series in {samples:?}"
    );
}

#[tokio::test]
async fn production_limits_refuse_an_outside_flood_through_the_router() {
    let _metrics = test_support::acquire().await;
    let app = Arc::new(livekit_webhook_router(websocket_state().await));

    // Far more than a source can earn back while the loop runs.
    let mut refused = 0;
    for _ in 0..2000 {
        if status(&app, &["203.0.113.7"]).await == StatusCode::TOO_MANY_REQUESTS {
            refused += 1;
        }
    }
    assert!(refused > 0, "the flood was never refused");
    assert_ne!(status(&app, &[]).await, StatusCode::TOO_MANY_REQUESTS);
}
