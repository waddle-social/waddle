//! Open-loop and closed-loop load against one or many tenant writers.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::task::JoinSet;
use tokio::time::sleep_until;
use waddle_tenancy::{TenantDb, TenantDbError};

use crate::shape::{build_message, run, ShapeKind};
use crate::stats::{EngineDelta, Sorted, TenantResult};

#[derive(Debug, Clone, Copy)]
pub enum Role {
    /// Poisson arrivals at this rate (messages per second).
    Open(f64),
    /// This many producers, each sending as soon as its last message is acknowledged.
    Closed(usize),
}

pub struct Window {
    pub start: Instant,
    pub end: Instant,
}

struct Recorder {
    window: Window,
    samples: Mutex<Vec<u64>>,
    offered: AtomicU64,
    completed: AtomicU64,
    errors: AtomicU64,
    shed: AtomicU64,
    started: AtomicU64,
    first_error: Mutex<Option<String>>,
}

impl Recorder {
    fn in_window(&self, t: Instant) -> bool {
        t >= self.window.start && t < self.window.end
    }

    fn record(&self, start: Instant, latency: Duration, result: &Result<(), TenantDbError>) {
        if !self.in_window(start) {
            return;
        }
        match result {
            Ok(()) => {
                self.completed.fetch_add(1, Ordering::Relaxed);
                if let Ok(mut samples) = self.samples.lock() {
                    samples.push(u64::try_from(latency.as_nanos()).unwrap_or(u64::MAX));
                }
            }
            Err(e) => {
                self.errors.fetch_add(1, Ordering::Relaxed);
                if let Ok(mut first) = self.first_error.lock() {
                    first.get_or_insert_with(|| e.to_string());
                }
            }
        }
    }
}

pub struct Tenant {
    id: usize,
    db: TenantDb,
    kind: ShapeKind,
    users: u64,
    next: AtomicU64,
    rec: Recorder,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct EngineSnapshot {
    commits: u64,
    batch_members: u64,
    max_batch: u64,
    hits: u64,
    fills: u64,
    first_use: u64,
    ineligible: u64,
    evictions: u64,
}

impl EngineSnapshot {
    fn take(db: &TenantDb) -> Self {
        let tx = db.tx_stats();
        let cache = db.stmt_cache_stats().writer;
        Self {
            commits: tx.commits,
            batch_members: tx.batch_members,
            max_batch: tx.max_batch,
            hits: cache.hits,
            fills: cache.fills,
            first_use: cache.first_use,
            ineligible: cache.ineligible,
            evictions: cache.evictions,
        }
    }

    fn since(self, before: Self) -> EngineDelta {
        EngineDelta {
            commits: self.commits.saturating_sub(before.commits),
            batch_members: self.batch_members.saturating_sub(before.batch_members),
            max_batch: self.max_batch,
            cache_hits: self.hits.saturating_sub(before.hits),
            cache_fills: self.fills.saturating_sub(before.fills),
            cache_first_use: self.first_use.saturating_sub(before.first_use),
            cache_ineligible: self.ineligible.saturating_sub(before.ineligible),
            cache_evictions: self.evictions.saturating_sub(before.evictions),
        }
    }
}

impl Tenant {
    pub fn new(id: usize, db: TenantDb, kind: ShapeKind, users: u64, window: Window) -> Arc<Self> {
        Arc::new(Self {
            id,
            db,
            kind,
            users,
            next: AtomicU64::new(0),
            rec: Recorder {
                window,
                samples: Mutex::new(Vec::new()),
                offered: AtomicU64::new(0),
                completed: AtomicU64::new(0),
                errors: AtomicU64::new(0),
                shed: AtomicU64::new(0),
                started: AtomicU64::new(0),
                first_error: Mutex::new(None),
            },
        })
    }

    /// Build one message (outside the timed region), then time it from the
    /// moment it is handed to the writer until its commit is acknowledged.
    async fn submit(&self) {
        let n = self.next.fetch_add(1, Ordering::Relaxed);
        let message = build_message(self.kind, self.id as u64 + 1, n, self.users, self.users);
        let start = Instant::now();
        if self.rec.in_window(start) {
            self.rec.started.fetch_add(1, Ordering::Relaxed);
        }
        let result: Result<(), TenantDbError> =
            self.db.transaction(move |tx| run(tx, message)).await;
        self.rec.record(start, start.elapsed(), &result);
    }
}

/// xorshift64 stream for Poisson inter-arrival times.
fn exponential(state: &mut u64, rate: f64) -> Duration {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    let u = ((*state >> 11) as f64 + 1.0) / ((1_u64 << 53) as f64 + 1.0);
    Duration::from_secs_f64(-u.ln() / rate)
}

async fn open_loop(t: Arc<Tenant>, rate: f64, seed: u64, max_inflight: u64, drain: Duration) {
    let mut state = (seed ^ (t.id as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15)) | 1;
    let inflight = Arc::new(AtomicU64::new(0));
    let mut set: JoinSet<()> = JoinSet::new();
    let mut next = Instant::now();
    let end = t.rec.window.end;
    while next < end {
        let now = Instant::now();
        while next <= now && next < end {
            let counted = next >= t.rec.window.start;
            if counted {
                t.rec.offered.fetch_add(1, Ordering::Relaxed);
            }
            if inflight.load(Ordering::Relaxed) >= max_inflight {
                if counted {
                    t.rec.shed.fetch_add(1, Ordering::Relaxed);
                }
            } else {
                inflight.fetch_add(1, Ordering::Relaxed);
                let (tenant, inflight) = (Arc::clone(&t), Arc::clone(&inflight));
                set.spawn(async move {
                    tenant.submit().await;
                    inflight.fetch_sub(1, Ordering::Relaxed);
                });
            }
            next += exponential(&mut state, rate);
        }
        while set.try_join_next().is_some() {}
        sleep_until(tokio::time::Instant::from_std(next.min(end))).await;
    }
    let drained = tokio::time::timeout(drain, async { while set.join_next().await.is_some() {} });
    if drained.await.is_err() {
        set.abort_all();
    }
}

async fn closed_loop(t: Arc<Tenant>, producers: usize, drain: Duration) {
    let end = t.rec.window.end;
    let mut set: JoinSet<()> = JoinSet::new();
    for _ in 0..producers {
        let tenant = Arc::clone(&t);
        set.spawn(async move {
            while Instant::now() < end {
                tenant.submit().await;
            }
        });
    }
    let drained = tokio::time::timeout(
        end.saturating_duration_since(Instant::now()) + drain,
        async { while set.join_next().await.is_some() {} },
    );
    if drained.await.is_err() {
        set.abort_all();
    }
}

pub struct LoadPlan {
    pub tenant: Arc<Tenant>,
    pub role: Role,
}

pub struct LoadConfig {
    pub seed: u64,
    pub max_inflight: u64,
    pub drain: Duration,
}

/// Run every tenant's load concurrently and return per-tenant results.
pub async fn run_load(
    plans: Vec<LoadPlan>,
    cfg: &LoadConfig,
    window: &Window,
) -> Vec<TenantResult> {
    let (start, end) = (window.start, window.end);
    let snapshots: Vec<Arc<Tenant>> = plans.iter().map(|p| Arc::clone(&p.tenant)).collect();
    let sampler = tokio::spawn(async move {
        sleep_until(tokio::time::Instant::from_std(start)).await;
        let before: Vec<EngineSnapshot> = snapshots
            .iter()
            .map(|t| EngineSnapshot::take(&t.db))
            .collect();
        sleep_until(tokio::time::Instant::from_std(end)).await;
        let after: Vec<EngineSnapshot> = snapshots
            .iter()
            .map(|t| EngineSnapshot::take(&t.db))
            .collect();
        (before, after)
    });
    let mut set: JoinSet<()> = JoinSet::new();
    for plan in &plans {
        let tenant = Arc::clone(&plan.tenant);
        match plan.role {
            Role::Open(rate) => {
                set.spawn(open_loop(
                    tenant,
                    rate,
                    cfg.seed,
                    cfg.max_inflight,
                    cfg.drain,
                ));
            }
            Role::Closed(n) => {
                set.spawn(closed_loop(tenant, n, cfg.drain));
            }
        }
    }
    while set.join_next().await.is_some() {}
    let (before, after) = sampler.await.unwrap_or_default();
    plans
        .iter()
        .enumerate()
        .map(|(i, plan)| {
            let t = &plan.tenant;
            let samples = t.rec.samples.lock().map(|s| s.clone()).unwrap_or_default();
            let completed = t.rec.completed.load(Ordering::Relaxed);
            let errors = t.rec.errors.load(Ordering::Relaxed);
            let offered = match plan.role {
                Role::Open(_) => t.rec.offered.load(Ordering::Relaxed),
                Role::Closed(_) => completed + errors,
            };
            let shed = t.rec.shed.load(Ordering::Relaxed);
            let engine = match (before.get(i), after.get(i)) {
                (Some(b), Some(a)) => a.since(*b),
                _ => EngineDelta::default(),
            };
            TenantResult {
                tenant: t.id,
                samples: Sorted::new(samples),
                offered,
                completed,
                errors,
                shed,
                unfinished: t
                    .rec
                    .started
                    .load(Ordering::Relaxed)
                    .saturating_sub(completed + errors),
                first_error: t.rec.first_error.lock().ok().and_then(|f| f.clone()),
                engine,
            }
        })
        .collect()
}
