//! Pre-authentication limits on LiveKit webhook deliveries (#1556): a flood
//! from outside the cluster is refused cheaply and never throttles the
//! deliveries the shared SFU sends straight to the in-cluster Service.
#![cfg(feature = "test-support")]

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode};
use axum::Router;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use tower::ServiceExt;
use waddle_server::test_support::{
    livekit_webhook_router_with_limits, register_livekit_webhook_counters, websocket_state,
    BudgetLimits, OutsideLimits, SourceLimits, WebhookAdmission, WebhookIngress,
    WebhookIngressLimits, WebhookRefusal,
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
    // One delivery per source and two per second for all of outside.
    let app = router(limits(1, 2)).await;

    let reached_handler = status(&app, &[]).await;
    assert_ne!(reached_handler, StatusCode::TOO_MANY_REQUESTS);

    // Flood one source past its allowance and many sources past the
    // outside budget.
    assert_eq!(status(&app, &["203.0.113.7"]).await, reached_handler);
    assert_eq!(
        status(&app, &["203.0.113.7"]).await,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(status(&app, &["203.0.113.8"]).await, reached_handler);
    for last_octet in 9..40 {
        let source = format!("203.0.113.{last_octet}");
        assert_eq!(
            status(&app, &[source.as_str()]).await,
            StatusCode::TOO_MANY_REQUESTS,
            "the outside budget is spent"
        );
    }

    // Deliveries straight to the Service are still admitted throughout.
    for _ in 0..100 {
        assert_eq!(status(&app, &[]).await, reached_handler);
    }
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

#[tokio::test]
async fn a_slow_outside_body_holds_no_slot_and_is_dropped() {
    let metrics = test_support::acquire().await;
    let app = router(WebhookIngressLimits {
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
    })
    .await;
    let source = ["203.0.113.7"];
    let token = unsigned_token();
    let reached_handler = status(&app, &source).await;

    // A body that never arrives, on the only outside slot's worth of budget.
    let stalled = tokio::spawn(app.clone().oneshot(delivery(
        &source,
        Some(&token),
        Body::from_stream(futures::stream::pending::<Result<Vec<u8>, std::io::Error>>()),
    )));
    tokio::task::yield_now().await;
    assert!(!stalled.is_finished());

    // Other outside deliveries are processed meanwhile.
    for _ in 0..5 {
        assert_eq!(status(&app, &source).await, reached_handler);
    }
    assert_eq!(count(&metrics, "rate_limited"), 0);

    let reply = stalled.await.expect("stalled delivery").expect("reply");
    assert_eq!(reply.status(), StatusCode::REQUEST_TIMEOUT);

    let reply = app
        .clone()
        .oneshot(delivery(&source, Some(&token), Body::from(vec![b'x'; 17])))
        .await
        .expect("reply");
    assert_eq!(reply.status(), StatusCode::PAYLOAD_TOO_LARGE);

    // The same body sent straight to the Service is the handler's to judge.
    let reply = app
        .clone()
        .oneshot(delivery(&[], Some(&token), Body::from(vec![b'x'; 17])))
        .await
        .expect("reply");
    assert_eq!(reply.status(), reached_handler);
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
    let app = router(WebhookIngressLimits::PRODUCTION).await;
    let app = Arc::new(app);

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
