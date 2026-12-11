//! Observe the configured SFUs at startup, on manifest publication, and on a
//! timer. Companion observations never change call routing or end calls.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime};

use futures::StreamExt;
use serde::Serialize;
use tokio_util::sync::CancellationToken;
use waddle_broker_core::identity::TenantId;
use waddle_sfu::{
    CaptionWorkerName, Companion, CompanionProbeApi, CompanionProbes, CompanionResults,
    CompanionSnapshot, CompanionState, LiveKitCompanionApi, TenantSfu,
};
use waddle_xmpp::telemetry::attributes::{SfuLabel, TenantLabel};
use waddle_xmpp::telemetry::call::{record_companion_snapshot_time, record_companion_status};

use super::tenant_routing::{ResolvedTenant, TenantHostResolver, TenantRoutingTable};

const PROBE_INTERVAL: Duration = Duration::from_secs(60);
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const SFU_CONCURRENCY: usize = 16;
const CAPTION_WORKER_ENV: &str = "WADDLE_CAPTION_WORKER_NAME";

/// The startup shared provider. None inside the slot means the deployment
/// has no shared SFU; an uninitialized slot means setup has not completed.
pub(crate) type SharedSfuSlot = Arc<OnceLock<Option<Arc<TenantSfu>>>>;

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum ReportedSfu {
    Shared,
    Dedicated,
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
pub(crate) struct CompanionReport {
    sfu: ReportedSfu,
    #[serde(flatten)]
    companions: CompanionResults,
}

fn report(sfu: &TenantSfu, kind: ReportedSfu) -> CompanionReport {
    CompanionReport {
        sfu: kind,
        companions: sfu.companions().snapshot().results,
    }
}

/// Copy shared observations into each tenant's status without repeating the
/// probes. Dedicated reports belong only to their configured tenant, even
/// when that tenant's calls policy is off. An invalid dedicated configuration
/// never inherits the shared SFU's report.
pub(crate) fn reports(
    table: &TenantRoutingTable,
    tenants: &[ResolvedTenant],
    shared: Option<&Arc<TenantSfu>>,
) -> BTreeMap<TenantId, CompanionReport> {
    let shared = shared.map(|p| report(p, ReportedSfu::Shared));
    let mut reports = BTreeMap::new();
    for tenant in tenants {
        let observed = match table.configured_sfu(&tenant.tenant_id) {
            Some((_, provider)) => provider.map(|p| report(&p.sfu, ReportedSfu::Dedicated)),
            None => shared,
        };
        if let Some(observed) = observed {
            reports.insert(tenant.tenant_id.clone(), observed);
        }
    }
    reports
}

type MetricKey = (TenantLabel, SfuLabel, Companion);

struct ProbeTarget {
    tenant: Option<TenantId>,
    sfu: Arc<TenantSfu>,
}

impl ProbeTarget {
    fn labels(&self) -> (TenantLabel, SfuLabel) {
        match &self.tenant {
            Some(id) => (TenantLabel::of(id), SfuLabel::Dedicated),
            None => (TenantLabel::UNKNOWN, SfuLabel::Shared),
        }
    }
}

fn targets(table: &TenantRoutingTable, shared: Option<&Arc<TenantSfu>>) -> Vec<ProbeTarget> {
    let mut targets = Vec::new();
    if let Some(shared) = shared {
        targets.push(ProbeTarget {
            tenant: None,
            sfu: Arc::clone(shared),
        });
    }
    targets.extend(
        table
            .companion_sfus()
            .map(|(tenant, dedicated)| ProbeTarget {
                tenant: Some(tenant.clone()),
                sfu: Arc::clone(&dedicated.sfu),
            }),
    );
    targets
}

async fn collect(
    targets: Vec<ProbeTarget>,
    api: &dyn CompanionProbeApi,
    worker: Option<&CaptionWorkerName>,
) -> Vec<(ProbeTarget, CompanionResults)> {
    futures::stream::iter(targets)
        .map(|target| async move {
            let results = CompanionProbes::collect(api, &target.sfu, worker, PROBE_TIMEOUT).await;
            (target, results)
        })
        .buffer_unordered(SFU_CONCURRENCY)
        .collect()
        .await
}

/// A failed probe beats missing, which beats ready. Tenants exceeding the
/// metric label budget collapse to the same unknown series, so the series
/// must reflect the worst state instead of depending on iteration order.
fn severity(state: CompanionState) -> u8 {
    match state {
        CompanionState::Ready => 0,
        CompanionState::Missing => 1,
        CompanionState::Failing => 2,
    }
}

fn sample(
    tally: &mut HashMap<MetricKey, (CompanionState, bool)>,
    target: &ProbeTarget,
    snapshot: CompanionSnapshot,
) {
    let (tenant, sfu) = target.labels();
    for companion in Companion::ALL {
        let state = snapshot.status(companion).state;
        let regressed = snapshot.regressed(companion);
        let entry = tally
            .entry((tenant, sfu, companion))
            .or_insert((state, regressed));
        if severity(state) > severity(entry.0) {
            entry.0 = state;
        }
        entry.1 |= regressed;
    }
}

fn publish(results: Vec<(ProbeTarget, CompanionResults)>, previous: &mut HashSet<MetricKey>) {
    let mut tally = HashMap::new();
    for (target, results) in results {
        let probes = target.sfu.companions();
        probes.publish(results);
        sample(&mut tally, &target, probes.snapshot());
    }
    let current: HashSet<_> = tally.keys().copied().collect();
    for &(tenant, sfu, companion) in previous.difference(&current) {
        record_companion_status(tenant, sfu, companion, None, false);
    }
    for ((tenant, sfu, companion), (state, regressed)) in tally {
        record_companion_status(tenant, sfu, companion, Some(state), regressed);
    }
    *previous = current;
    let unix_seconds = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    record_companion_snapshot_time(unix_seconds);
}

/// Launch one bounded sweep for all current SFUs. A manifest update cancels
/// the old pass and starts a new one, even when it reuses provider handles.
/// Discard results unless the exact routing snapshot is still current.
pub(crate) fn spawn(
    resolver: Arc<TenantHostResolver>,
    shared: Option<Arc<TenantSfu>>,
    stop: CancellationToken,
) {
    let worker = std::env::var(CAPTION_WORKER_ENV)
        .ok()
        .and_then(|name| CaptionWorkerName::new(&name));
    tokio::spawn(run(
        resolver,
        shared,
        stop,
        LiveKitCompanionApi,
        worker,
        PROBE_INTERVAL,
    ));
}

/// Exercise the production sweep loop with an injected, non-network probe API.
#[cfg(feature = "test-support")]
pub fn spawn_companion_probes_for_test(
    resolver: Arc<TenantHostResolver>,
    shared: Option<Arc<TenantSfu>>,
    stop: CancellationToken,
    api: impl CompanionProbeApi + 'static,
    worker: Option<CaptionWorkerName>,
    interval: Duration,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(run(resolver, shared, stop, api, worker, interval))
}

async fn run(
    resolver: Arc<TenantHostResolver>,
    shared: Option<Arc<TenantSfu>>,
    stop: CancellationToken,
    api: impl CompanionProbeApi,
    worker: Option<CaptionWorkerName>,
    interval: Duration,
) {
    let mut updates = resolver.subscribe_table_updates();
    let mut previous = HashSet::new();
    loop {
        updates.borrow_and_update();
        if let Ok(table) = resolver.snapshot() {
            let results = tokio::select! {
                biased;
                () = stop.cancelled() => return,
                result = updates.changed() => {
                    if result.is_err() { return; }
                    continue;
                }
                results = collect(targets(&table, shared.as_ref()), &api, worker.as_ref()) => results,
            };
            if !resolver.with_current_table(&table, || publish(results, &mut previous)) {
                continue;
            }
        }
        tokio::select! {
            () = stop.cancelled() => return,
            result = updates.changed() => {
                if result.is_err() { return; }
            }
            () = tokio::time::sleep(interval) => {}
        }
    }
}
