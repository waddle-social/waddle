//! Admission in front of the LiveKit webhook handler.
//!
//! Everything here runs before a signing key is looked up, a signature is
//! verified or a tenant is resolved. The limits on starting a delivery are
//! decided from request headers alone. An outside delivery that passes them
//! then has its body read under a size and time bound and waits a bounded
//! time for a slot, so those two refusals come after reading the body.
//!
//! A delivery that entered through the gateway carries the
//! `X-Forwarded-For` element the gateway appended; a delivery sent straight
//! to the in-cluster Service carries none. Gateway-forwarded deliveries are
//! held to a per-source allowance and to their own aggregate budget, so a
//! flood from outside the cluster cannot spend the budget in-cluster
//! deliveries run on (#1556). The trust assumption and the derivation of the
//! numbers are in `infrastructure/waddle.cloud/docs/livekit-webhooks.md`.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::header::AUTHORIZATION;
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::Router;
use futures::StreamExt;
use tokio::sync::{Semaphore, SemaphorePermit};
use waddle_sfu::validate_webhook_authorization_header;
use waddle_xmpp::telemetry::attributes::{SfuLabel, TenantLabel, WebhookEventType, WebhookOutcome};
use waddle_xmpp::telemetry::call::add_webhook_event;

/// The header a gateway appends its peer's address to.
const X_FORWARDED_FOR: &str = "x-forwarded-for";

/// A bound on deliveries started per second and deliveries in progress.
#[derive(Debug, Clone, Copy)]
pub struct BudgetLimits {
    pub per_second: usize,
    pub concurrent: usize,
}

/// Bounds on gateway-forwarded deliveries together.
#[derive(Debug, Clone, Copy)]
pub struct OutsideLimits {
    pub budget: BudgetLimits,
    /// How long a started delivery may wait for one in progress to finish.
    /// LiveKit retries without jitter, so a recovering SFU's deliveries
    /// arrive together and are queued this long, not refused.
    pub slot_wait: Duration,
    /// How long its body may take to arrive, and how large it may be. The
    /// body is read before a slot is taken, so a slow sender holds none.
    pub body_timeout: Duration,
    pub body_bytes: usize,
}

/// The allowance of one outside source.
#[derive(Debug, Clone, Copy)]
pub struct SourceLimits {
    /// Deliveries a source that has been idle may send at once.
    pub burst: u32,
    /// Time for a source to earn one more delivery.
    pub refill: Duration,
    /// Sources tracked at once. While all are active, a further source is
    /// held to the outside budget alone.
    pub max_sources: usize,
}

/// Every limit the webhook route enforces before authentication.
#[derive(Debug, Clone, Copy)]
pub struct WebhookIngressLimits {
    /// Deliveries sent straight to the Service: process protection only.
    pub in_cluster: BudgetLimits,
    /// All gateway-forwarded deliveries together.
    pub outside: OutsideLimits,
    /// Each gateway-forwarded source.
    pub source: SourceLimits,
}

impl WebhookIngressLimits {
    /// Derived from LiveKit v1.13.11's notifier: five attempts at 0, 1, 3, 7
    /// and 15 seconds, and one delivery in flight per room. A source whose
    /// rooms all retry in step is admitted `burst` at once, then what it
    /// earned since: 100 + 50 + 100 + 100 + 100 = 450 rooms before any event
    /// is abandoned. The outside budget carries five sources at their
    /// sustained rate, or the first attempt of two and a half full bursts.
    pub const PRODUCTION: Self = Self {
        in_cluster: BudgetLimits {
            per_second: 512,
            concurrent: 32,
        },
        outside: OutsideLimits {
            budget: BudgetLimits {
                per_second: 256,
                concurrent: 32,
            },
            slot_wait: Duration::from_millis(250),
            body_timeout: Duration::from_secs(2),
            body_bytes: 64 * 1024,
        },
        source: SourceLimits {
            burst: 100,
            refill: Duration::from_millis(20),
            max_sources: 4096,
        },
    };
}

/// Why a delivery was turned away before authentication.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebhookRefusal {
    /// The outside source spent its allowance.
    SourceRateLimited,
    /// Gateway-forwarded deliveries together spent the outside budget.
    OutsideBudgetSpent,
    /// An outside delivery's body did not arrive in time.
    OutsideBodyTimedOut,
    /// An outside delivery's body was over the size bound.
    OutsideBodyTooLarge,
    /// An outside delivery's body could not be read to its end.
    OutsideBodyUnreadable,
    /// In-cluster deliveries spent the process budget.
    InClusterBudgetSpent,
    /// The authorization header is not a bearer compact JWT.
    MalformedAuthorization,
}

/// Held while an admitted delivery is in progress.
#[derive(Debug)]
pub struct InProgress<'a> {
    _slot: SemaphorePermit<'a>,
}

/// A delivery that passed the limits on starting one.
#[derive(Debug)]
pub enum WebhookAdmission<'a> {
    /// Sent straight to the Service, and in progress.
    InCluster(InProgress<'a>),
    /// Gateway-forwarded. Its body is read first, then it takes a slot with
    /// [`WebhookIngress::outside_slot`].
    Outside,
}

/// The pre-authentication admission state of one webhook router.
#[derive(Debug)]
pub struct WebhookIngress {
    in_cluster: Budget,
    outside: Budget,
    outside_limits: OutsideLimits,
    sources: SourceAllowances,
}

impl WebhookIngress {
    #[must_use]
    pub fn new(limits: WebhookIngressLimits) -> Self {
        Self {
            in_cluster: Budget::new(limits.in_cluster),
            outside: Budget::new(limits.outside.budget),
            outside_limits: limits.outside,
            sources: SourceAllowances::new(limits.source),
        }
    }

    /// Decide whether a delivery with these headers may start at `now`.
    ///
    /// # Errors
    /// Returns the limit that refused it, or that its authorization header
    /// is malformed.
    pub fn admit_at(
        &self,
        headers: &HeaderMap,
        now: Instant,
    ) -> Result<WebhookAdmission<'_>, WebhookRefusal> {
        let source = forwarded_source(headers);
        // An outside source pays for every request, whatever its shape, so a
        // flood of malformed requests is refused as a flood.
        if let Some(source) = source {
            if !self.sources.try_take_at(source, now) {
                return Err(WebhookRefusal::SourceRateLimited);
            }
        }
        let authorization = headers
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().ok());
        if validate_webhook_authorization_header(authorization).is_err() {
            return Err(WebhookRefusal::MalformedAuthorization);
        }
        if source.is_some() {
            return if self.outside.try_start_at(now) {
                Ok(WebhookAdmission::Outside)
            } else {
                Err(WebhookRefusal::OutsideBudgetSpent)
            };
        }
        let slot = self
            .in_cluster
            .try_slot()
            .filter(|_| self.in_cluster.try_start_at(now))
            .ok_or(WebhookRefusal::InClusterBudgetSpent)?;
        Ok(WebhookAdmission::InCluster(InProgress { _slot: slot }))
    }

    /// Take a slot for a started outside delivery, waiting a bounded time
    /// for one in progress to finish.
    ///
    /// # Errors
    /// Returns [`WebhookRefusal::OutsideBudgetSpent`] if none came free.
    pub async fn outside_slot(&self) -> Result<InProgress<'_>, WebhookRefusal> {
        match tokio::time::timeout(
            self.outside_limits.slot_wait,
            self.outside.concurrent.acquire(),
        )
        .await
        {
            Ok(Ok(slot)) => Ok(InProgress { _slot: slot }),
            Ok(Err(_)) | Err(_) => Err(WebhookRefusal::OutsideBudgetSpent),
        }
    }

    /// Outside sources currently holding state.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn tracked_sources(&self) -> usize {
        self.sources.tracked()
    }
}

/// Put this admission in front of `routes`.
pub(crate) fn guard(routes: Router, limits: WebhookIngressLimits) -> Router {
    routes.layer(middleware::from_fn_with_state(
        Arc::new(WebhookIngress::new(limits)),
        admit_webhook_ingress,
    ))
}

/// Refuse a delivery over its limits before any authentication work.
async fn admit_webhook_ingress(
    State(ingress): State<Arc<WebhookIngress>>,
    request: Request,
    next: Next,
) -> Response {
    match ingress.admit_at(request.headers(), Instant::now()) {
        Ok(WebhookAdmission::InCluster(_in_progress)) => next.run(request).await,
        Ok(WebhookAdmission::Outside) => {
            let limits = ingress.outside_limits;
            let (parts, body) = request.into_parts();
            let read = tokio::time::timeout(
                limits.body_timeout,
                read_outside_body(body, limits.body_bytes),
            );
            let body = match read.await {
                Ok(Ok(body)) => body,
                Ok(Err(refusal)) => return refuse(refusal),
                Err(_) => return refuse(WebhookRefusal::OutsideBodyTimedOut),
            };
            match ingress.outside_slot().await {
                Ok(_in_progress) => next.run(Request::from_parts(parts, Body::from(body))).await,
                Err(refusal) => refuse(refusal),
            }
        }
        Err(refusal) => refuse(refusal),
    }
}

async fn read_outside_body(body: Body, limit: usize) -> Result<Bytes, WebhookRefusal> {
    let mut chunks = body.into_data_stream();
    let mut read = Vec::new();
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk.map_err(|_| WebhookRefusal::OutsideBodyUnreadable)?;
        if chunk.len() > limit - read.len() {
            return Err(WebhookRefusal::OutsideBodyTooLarge);
        }
        read.extend_from_slice(&chunk);
    }
    Ok(Bytes::from(read))
}

/// Count a refusal and answer it. LiveKit retries a `429` and a `5xx` and
/// drops the event on anything else, so only a refusal a retry cannot cure
/// gets another status.
fn refuse(refusal: WebhookRefusal) -> Response {
    let (outcome, status) = match refusal {
        // A late body is refused to protect the outside budget, like the
        // other outside limits, and an honest sender's next attempt succeeds.
        WebhookRefusal::SourceRateLimited
        | WebhookRefusal::OutsideBudgetSpent
        | WebhookRefusal::OutsideBodyTimedOut => {
            (WebhookOutcome::RateLimited, StatusCode::TOO_MANY_REQUESTS)
        }
        WebhookRefusal::InClusterBudgetSpent => (
            WebhookOutcome::RetryableFailure,
            StatusCode::TOO_MANY_REQUESTS,
        ),
        WebhookRefusal::MalformedAuthorization => {
            (WebhookOutcome::SignatureFailed, StatusCode::UNAUTHORIZED)
        }
        // Never decoded, and the same body again would be as large.
        WebhookRefusal::OutsideBodyTooLarge => {
            (WebhookOutcome::DecodeFailed, StatusCode::PAYLOAD_TOO_LARGE)
        }
        // The connection broke; the sender sees that and tries again.
        WebhookRefusal::OutsideBodyUnreadable => (
            WebhookOutcome::RetryableFailure,
            StatusCode::SERVICE_UNAVAILABLE,
        ),
    };
    add_webhook_event(
        1,
        TenantLabel::UNKNOWN,
        SfuLabel::Unknown,
        WebhookEventType::Unknown,
        outcome,
    );
    status.into_response()
}

/// Who the gateway says sent a delivery. An IPv6 sender controls its whole
/// /64, so that prefix is one source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Source {
    V4(Ipv4Addr),
    V6Network(u64),
    /// Forwarded, but the appended element is not an address.
    Unattributed,
}

impl From<IpAddr> for Source {
    fn from(address: IpAddr) -> Self {
        match address.to_canonical() {
            IpAddr::V4(address) => Self::V4(address),
            IpAddr::V6(address) => {
                let [a, b, c, d, ..] = address.segments();
                Self::V6Network(
                    u64::from(a) << 48 | u64::from(b) << 32 | u64::from(c) << 16 | u64::from(d),
                )
            }
        }
    }
}

/// The source of a gateway-forwarded delivery, or `None` for one sent
/// straight to the Service. Only the last element counts: the gateway
/// appended it, and the sender wrote everything before it.
fn forwarded_source(headers: &HeaderMap) -> Option<Source> {
    let appended = headers.get_all(X_FORWARDED_FOR).iter().next_back()?;
    // Bytes, not text: the sender may have written anything before the
    // last comma, and must not be able to hide the appended address with it.
    Some(
        appended
            .as_bytes()
            .rsplit(|byte| *byte == b',')
            .next()
            .and_then(|element| std::str::from_utf8(element).ok())
            .and_then(|element| element.trim().parse::<IpAddr>().ok())
            .map_or(Source::Unattributed, Source::from),
    )
}

/// A fixed one-second window and an in-progress bound, with no per-caller
/// state.
#[derive(Debug)]
struct Budget {
    per_second: usize,
    window: Mutex<(Instant, usize)>,
    concurrent: Semaphore,
}

impl Budget {
    fn new(limits: BudgetLimits) -> Self {
        Self {
            per_second: limits.per_second,
            window: Mutex::new((Instant::now(), 0)),
            concurrent: Semaphore::new(limits.concurrent),
        }
    }

    fn try_slot(&self) -> Option<SemaphorePermit<'_>> {
        self.concurrent.try_acquire().ok()
    }

    fn try_start_at(&self, now: Instant) -> bool {
        let mut window = self
            .window
            .lock()
            .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
        if now.saturating_duration_since(window.0) >= Duration::from_secs(1) {
            *window = (now, 0);
        }
        if window.1 >= self.per_second {
            return false;
        }
        window.1 += 1;
        true
    }
}

/// One allowance per outside source. Each is the instant its source will
/// have earned back everything it has spent, so a source whose instant has
/// passed is indistinguishable from one never seen and can be forgotten.
#[derive(Debug)]
struct SourceAllowances {
    limits: SourceLimits,
    /// How far ahead of `now` a source's instant may run: `burst - 1` refills.
    tolerance: Duration,
    state: Mutex<SourceState>,
}

#[derive(Debug)]
struct SourceState {
    replenished_at: HashMap<Source, Instant>,
    takes_since_sweep: usize,
    swept_at: Option<Instant>,
}

impl SourceAllowances {
    /// A full table is swept once in this many takes per entry it holds, so
    /// a take costs a bounded number of entry visits on average however a
    /// flood arranges its sources. It is also swept once a refill has passed
    /// since the last sweep, so a table left full by sources that have since
    /// earned everything back admits no new source untracked.
    const TAKES_PER_SWEPT_ENTRY: usize = 16;

    fn new(limits: SourceLimits) -> Self {
        Self {
            limits,
            tolerance: limits.refill * limits.burst.saturating_sub(1),
            state: Mutex::new(SourceState {
                replenished_at: HashMap::new(),
                takes_since_sweep: 0,
                swept_at: None,
            }),
        }
    }

    /// Spend one delivery of `source`'s allowance. A full table first
    /// forgets the sources that have earned everything back. Only while it is
    /// full of sources still spending is a further source admitted untracked:
    /// refusing it would let a many-source flood lock out a dedicated SFU
    /// that had been idle, and the outside budget bounds what it can start
    /// either way.
    fn try_take_at(&self, source: Source, now: Instant) -> bool {
        if self.limits.burst == 0 {
            return false;
        }
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
        state.takes_since_sweep = state.takes_since_sweep.saturating_add(1);
        if !state.replenished_at.contains_key(&source)
            && state.replenished_at.len() >= self.limits.max_sources
        {
            let sweep_due = state.takes_since_sweep
                >= (self.limits.max_sources / Self::TAKES_PER_SWEPT_ENTRY).max(1)
                || state
                    .swept_at
                    .is_none_or(|at| now.saturating_duration_since(at) >= self.limits.refill);
            if sweep_due {
                state.replenished_at.retain(|_, at| *at > now);
                state.takes_since_sweep = 0;
                state.swept_at = Some(now);
            }
            if state.replenished_at.len() >= self.limits.max_sources {
                return true;
            }
        }
        let replenished_at = state.replenished_at.entry(source).or_insert(now);
        if replenished_at.saturating_duration_since(now) > self.tolerance {
            return false;
        }
        *replenished_at = (*replenished_at).max(now) + self.limits.refill;
        true
    }

    #[cfg(feature = "test-support")]
    fn tracked(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison)
            .replenished_at
            .len()
    }
}
