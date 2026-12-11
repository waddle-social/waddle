//! Server-to-operator tenant health: asks the running server which tenants it is actually serving.
//!
//! A tenant can be fully reconciled in Kubernetes and still be disabled inside the server (for
//! example when its database lineage fails verification). The server reports its served set on an
//! in-cluster admin listener and the operator uses it to make `Ready` truthful.
//! The same report carries companion health independently of tenant readiness.

use std::collections::BTreeMap;
use std::time::Duration;

use http::{Method, Request};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client as HyperClient;
use hyper_util::rt::TokioExecutor;
use serde::Deserialize;
use waddle_operator_crd::TenantSfuCompanions;

/// Fixed in-cluster admin port exposed by the server (`WADDLE_ADMIN_ADDR`).
pub const ADMIN_PORT: i32 = 3001;
/// Container and Service port name for the admin listener.
pub const ADMIN_PORT_NAME: &str = "admin";

const POLL_TIMEOUT: Duration = Duration::from_secs(3);

/// What the server says about a tenant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServingState {
    /// The server reports the tenant in its served set.
    Serving,
    /// The server answered and the tenant is not in its served set.
    NotServing,
    /// The server could not be asked (starting, unreachable); the state is unknown.
    Unknown(String),
}

/// Companion health as reported by the server for one tenant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompanionObservation {
    /// No companion report was available; keep the last observation.
    Unreported,
    /// The server reported a snapshot, or confirmed that this tenant has no SFU.
    Reported(Option<TenantSfuCompanions>),
}

impl CompanionObservation {
    /// Apply an authoritative observation, leaving the old status if none was reported.
    pub fn update(self, status: &mut Option<TenantSfuCompanions>) {
        if let Self::Reported(reported) = self {
            *status = reported;
        }
    }
}

/// One tenant's state from the server's admin report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TenantObservation {
    /// Whether the server is serving the tenant.
    pub serving: ServingState,
    /// Independent SFU companion status.
    pub companions: CompanionObservation,
}

impl TenantObservation {
    fn unreachable(reason: String) -> Self {
        Self {
            serving: ServingState::Unknown(reason),
            companions: CompanionObservation::Unreported,
        }
    }
}

#[derive(Debug, Deserialize)]
struct TenantReport {
    serving: Vec<String>,
    companions: Option<BTreeMap<String, TenantSfuCompanions>>,
}

impl TenantReport {
    fn observe(&self, tenant_id: &str) -> TenantObservation {
        let companions = match &self.companions {
            Some(reported) => CompanionObservation::Reported(
                reported
                    .iter()
                    .find(|(id, _)| id.eq_ignore_ascii_case(tenant_id))
                    .map(|(_, status)| status.clone()),
            ),
            None => CompanionObservation::Unreported,
        };
        TenantObservation {
            serving: classify(&self.serving, tenant_id),
            companions,
        }
    }
}

/// Parses the admin `/tenants` body.
///
/// # Errors
/// Returns a message if the body is not the expected JSON document.
fn parse_report(body: &[u8]) -> Result<TenantReport, String> {
    serde_json::from_slice(body).map_err(|err| format!("invalid admin response: {err}"))
}

/// Classifies `tenant_id` against a served set.
#[must_use]
pub fn classify(served: &[String], tenant_id: &str) -> ServingState {
    if served.iter().any(|t| t.eq_ignore_ascii_case(tenant_id)) {
        ServingState::Serving
    } else {
        ServingState::NotServing
    }
}

/// Admin endpoint URL for a server workload Service.
#[must_use]
pub fn admin_url(workload: &str, namespace: &str) -> String {
    format!("http://{workload}.{namespace}.svc:{ADMIN_PORT}/tenants")
}

/// Fetches the served tenant set from the server's admin listener.
///
/// # Errors
/// Returns a message describing why the set could not be read.
async fn fetch_report(url: &str) -> Result<TenantReport, String> {
    let client: HyperClient<HttpConnector, Full<Bytes>> =
        HyperClient::builder(TokioExecutor::new()).build(HttpConnector::new());
    let request = Request::builder()
        .method(Method::GET)
        .uri(url)
        .body(Full::new(Bytes::new()))
        .map_err(|err| err.to_string())?;
    let fut = async {
        let response = client.request(request).await.map_err(|e| e.to_string())?;
        if !response.status().is_success() {
            return Err(format!("admin endpoint returned {}", response.status()));
        }
        let body = response
            .into_body()
            .collect()
            .await
            .map_err(|e| e.to_string())?
            .to_bytes();
        parse_report(&body)
    };
    tokio::time::timeout(POLL_TIMEOUT, fut)
        .await
        .map_err(|_| "admin endpoint timed out".to_owned())?
}

/// Reads the admin report and classifies one tenant.
pub async fn tenant_state(workload: &str, namespace: &str, tenant_id: &str) -> TenantObservation {
    match fetch_report(&admin_url(workload, namespace)).await {
        Ok(report) => report.observe(tenant_id),
        Err(reason) => TenantObservation::unreachable(reason),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_classifies() {
        let served = parse_report(br#"{"serving":["waddle.social","rawkode.chat"]}"#)
            .expect("valid body")
            .serving;
        assert_eq!(classify(&served, "rawkode.chat"), ServingState::Serving);
        assert_eq!(classify(&served, "RAWKODE.chat"), ServingState::Serving);
        assert_eq!(
            classify(&served, "rawkode.academy"),
            ServingState::NotServing
        );
    }

    #[test]
    fn rejects_garbage() {
        assert!(parse_report(b"nope").is_err());
    }

    #[test]
    fn companion_observations_report_change_clear_and_unreported() {
        let body = br#"{
            "serving": ["waddle.social", "rawkode.chat"],
            "companions": {
                "waddle.social": {
                    "sfu": "dedicated",
                    "version": {"state": "missing", "reason": "Not exposed"},
                    "recorder": {"state": "ready", "reason": "Answered"},
                    "captions": {"state": "failing", "reason": "Timeout"}
                }
            }
        }"#;
        let report = parse_report(body).expect("valid body");
        let tenant = report.observe("WADDLE.social");
        assert_eq!(tenant.serving, ServingState::Serving);
        let mut status = None;
        tenant.companions.update(&mut status);
        let value = serde_json::to_value(&status).expect("status JSON");
        assert_eq!(
            value,
            serde_json::json!({
                "sfu": "dedicated",
                "version": {"state": "missing", "reason": "Not exposed"},
                "recorder": {"state": "ready", "reason": "Answered"},
                "captions": {"state": "failing", "reason": "Timeout"}
            })
        );

        // An older server has not made an observation, so preserve the last report.
        let previous = status.clone();
        parse_report(br#"{"serving":["waddle.social"]}"#)
            .expect("older response")
            .observe("waddle.social")
            .companions
            .update(&mut status);
        assert_eq!(status, previous);
        TenantObservation::unreachable("timed out".to_owned())
            .companions
            .update(&mut status);
        assert_eq!(status, previous);

        // A later report can restore readiness without changing the tenant's serving state.
        let mut recovered: serde_json::Value = serde_json::from_slice(body).expect("report JSON");
        recovered["companions"]["waddle.social"]["captions"] =
            serde_json::json!({"state": "ready", "reason": "Answered"});
        parse_report(&serde_json::to_vec(&recovered).expect("report body"))
            .expect("recovered report")
            .observe("waddle.social")
            .companions
            .update(&mut status);
        assert_eq!(
            serde_json::to_value(&status).expect("status JSON")["captions"]["state"],
            "ready"
        );

        // An authoritative report without this tenant's SFU clears its status.
        parse_report(br#"{"serving":["waddle.social"],"companions":{}}"#)
            .expect("no SFU report")
            .observe("waddle.social")
            .companions
            .update(&mut status);
        assert_eq!(status, None);
    }

    #[test]
    fn builds_url() {
        assert_eq!(
            admin_url("waddle", "waddle-next"),
            "http://waddle.waddle-next.svc:3001/tenants"
        );
    }
}
