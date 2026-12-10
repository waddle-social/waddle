//! Exact percentiles from sorted samples and per-group summaries.

use serde_json::{json, Value};

/// Latency samples in nanoseconds, sorted ascending.
pub struct Sorted(Vec<u64>);

impl Sorted {
    pub fn new(mut samples: Vec<u64>) -> Self {
        samples.sort_unstable();
        Self(samples)
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Nearest-rank percentile (`p` in 0..=100), in milliseconds.
    pub fn percentile_ms(&self, p: f64) -> Option<f64> {
        if self.0.is_empty() {
            return None;
        }
        let rank = ((p / 100.0) * self.0.len() as f64).ceil().max(1.0) as usize;
        let idx = rank.min(self.0.len()) - 1;
        self.0.get(idx).map(|ns| *ns as f64 / 1e6)
    }

    pub fn max_ms(&self) -> Option<f64> {
        self.0.last().map(|ns| *ns as f64 / 1e6)
    }

    pub fn mean_ms(&self) -> Option<f64> {
        if self.0.is_empty() {
            return None;
        }
        let sum: u128 = self.0.iter().map(|v| u128::from(*v)).sum();
        Some(sum as f64 / self.0.len() as f64 / 1e6)
    }
}

/// Counters the writer reports for one tenant, as differences over the
/// measured window.
#[derive(Debug, Clone, Copy, Default)]
pub struct EngineDelta {
    pub commits: u64,
    pub batch_members: u64,
    pub max_batch: u64,
    pub cache_hits: u64,
    pub cache_fills: u64,
    pub cache_first_use: u64,
    pub cache_ineligible: u64,
    pub cache_evictions: u64,
}

impl EngineDelta {
    pub fn add(&mut self, other: &Self) {
        self.commits += other.commits;
        self.batch_members += other.batch_members;
        self.max_batch = self.max_batch.max(other.max_batch);
        self.cache_hits += other.cache_hits;
        self.cache_fills += other.cache_fills;
        self.cache_first_use += other.cache_first_use;
        self.cache_ineligible += other.cache_ineligible;
        self.cache_evictions += other.cache_evictions;
    }

    pub fn mean_batch(&self) -> Option<f64> {
        (self.commits > 0).then(|| self.batch_members as f64 / self.commits as f64)
    }

    pub fn cache_hit_rate(&self) -> Option<f64> {
        let total =
            self.cache_hits + self.cache_fills + self.cache_first_use + self.cache_ineligible;
        (total > 0).then(|| self.cache_hits as f64 / total as f64)
    }

    pub fn to_json(self) -> Value {
        json!({
            "commits": self.commits,
            "batch_members": self.batch_members,
            "mean_batch": self.mean_batch(),
            "max_batch_so_far": self.max_batch,
            "stmt_cache_writer": {
                "hits": self.cache_hits,
                "fills": self.cache_fills,
                "first_use": self.cache_first_use,
                "ineligible": self.cache_ineligible,
                "evictions": self.cache_evictions,
                "hit_rate": self.cache_hit_rate(),
            },
        })
    }
}

/// What one tenant recorded inside the measured window.
pub struct TenantResult {
    pub tenant: usize,
    pub samples: Sorted,
    pub offered: u64,
    pub completed: u64,
    pub errors: u64,
    pub shed: u64,
    pub unfinished: u64,
    pub first_error: Option<String>,
    pub engine: EngineDelta,
}

/// A group of tenants summarised together (all, hot, cold).
pub struct GroupSummary {
    pub name: &'static str,
    pub tenants: usize,
    pub offered: u64,
    pub completed: u64,
    pub errors: u64,
    pub shed: u64,
    pub unfinished: u64,
    pub throughput: f64,
    pub p50: Option<f64>,
    pub p95: Option<f64>,
    pub p99: Option<f64>,
    pub max: Option<f64>,
    pub mean: Option<f64>,
    /// Smallest, median and largest per-tenant p99 (ms).
    pub tenant_p99: Option<[f64; 3]>,
    pub engine: EngineDelta,
    pub first_error: Option<String>,
}

pub fn summarise(name: &'static str, results: &[&TenantResult], window_secs: f64) -> GroupSummary {
    let mut all: Vec<u64> = Vec::new();
    let mut engine = EngineDelta::default();
    let (mut offered, mut completed, mut errors, mut shed, mut unfinished) = (0, 0, 0, 0, 0);
    let mut first_error = None;
    let mut per_tenant: Vec<f64> = Vec::new();
    for r in results {
        all.extend(r.samples.0.iter().copied());
        engine.add(&r.engine);
        offered += r.offered;
        completed += r.completed;
        errors += r.errors;
        shed += r.shed;
        unfinished += r.unfinished;
        if first_error.is_none() {
            first_error.clone_from(&r.first_error);
        }
        if let Some(p) = r.samples.percentile_ms(99.0) {
            per_tenant.push(p);
        }
    }
    per_tenant.sort_by(f64::total_cmp);
    let tenant_p99 = match (per_tenant.first(), per_tenant.last()) {
        (Some(lo), Some(hi)) => Some([*lo, per_tenant[per_tenant.len() / 2], *hi]),
        _ => None,
    };
    let sorted = Sorted::new(all);
    GroupSummary {
        name,
        tenants: results.len(),
        offered,
        completed,
        errors,
        shed,
        unfinished,
        throughput: completed as f64 / window_secs,
        p50: sorted.percentile_ms(50.0),
        p95: sorted.percentile_ms(95.0),
        p99: sorted.percentile_ms(99.0),
        max: sorted.max_ms(),
        mean: sorted.mean_ms(),
        tenant_p99,
        engine,
        first_error,
    }
}

impl GroupSummary {
    pub fn to_json(&self) -> Value {
        json!({
            "tenants": self.tenants,
            "offered": self.offered,
            "completed": self.completed,
            "errors": self.errors,
            "shed": self.shed,
            "unfinished_at_drain": self.unfinished,
            "throughput_msg_s": self.throughput,
            "latency_ms": {
                "p50": self.p50, "p95": self.p95, "p99": self.p99,
                "max": self.max, "mean": self.mean,
            },
            "per_tenant_p99_ms": self.tenant_p99.map(|[lo, mid, hi]| json!({"min": lo, "median": mid, "max": hi})),
            "engine": self.engine.to_json(),
            "first_error": self.first_error,
        })
    }
}
