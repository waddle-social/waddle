//! Command-line flags.

use std::path::PathBuf;

use clap::{Parser, ValueEnum};

use crate::shape::ShapeKind;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum LoadMode {
    /// Poisson arrivals at a fixed rate per tenant; latency includes queueing.
    Open,
    /// N producers per tenant, each sending when its previous message is acknowledged.
    Closed,
}

impl LoadMode {
    pub fn name(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
        }
    }
}

/// Benchmark of the acknowledgement latency of the per-tenant writer
/// (`waddle_tenancy::TenantDb::transaction`) with a realistic ingress message.
#[derive(Debug, Parser)]
#[command(name = "writer-latency", version)]
pub struct Args {
    /// Load generator.
    #[arg(long, value_enum, default_value_t = LoadMode::Open)]
    pub load: LoadMode,
    /// Message shape: 34 statements (full) or the 10-statement subset (light).
    #[arg(long, value_enum, default_value_t = ShapeKind::Full)]
    pub shape: ShapeKind,
    /// Open loop: arrival rate per tenant in messages per second (the cold
    /// tenants' rate with --hot-tenant).
    #[arg(long, default_value_t = 25.0)]
    pub rate: f64,
    /// Closed loop: producers per tenant (the hot tenant's with --hot-tenant).
    #[arg(long, default_value_t = 16)]
    pub producers: usize,
    /// Number of tenant files, each with its own TenantDb, in this process.
    #[arg(long, default_value_t = 1)]
    pub tenants: usize,
    /// Tenant 0 runs saturated (closed loop, --producers); the others run
    /// open loop at --rate. Cold tenants are reported separately.
    #[arg(long)]
    pub hot_tenant: bool,
    /// Seconds of load before measuring starts.
    #[arg(long, default_value_t = 5)]
    pub warmup_secs: u64,
    /// Seconds of measured load.
    #[arg(long, default_value_t = 20)]
    pub duration_secs: u64,
    /// TenantDbOptions::group_commit_max (1 disables batching).
    #[arg(long, default_value_t = 16)]
    pub group_commit_max: usize,
    /// TenantDbOptions::group_commit_budget in milliseconds.
    #[arg(long, default_value_t = 10)]
    pub group_commit_budget_ms: u64,
    /// Open loop: arrivals are shed (counted, not sent) while this many
    /// messages of the tenant are in flight.
    #[arg(long, default_value_t = 5000)]
    pub max_inflight: u64,
    /// Seed of the arrival process (each tenant derives its own from it).
    #[arg(long, default_value_t = 42)]
    pub seed: u64,
    /// Seeded SM streams, sessions and distinct users per tenant file.
    #[arg(long, default_value_t = 1000)]
    pub seed_rows: u64,
    /// Tokio worker threads of the load generator (writers have their own threads).
    #[arg(long, default_value_t = 2)]
    pub worker_threads: usize,
    /// Seconds to wait for in-flight messages after the window closes.
    #[arg(long, default_value_t = 10)]
    pub drain_secs: u64,
    /// Directory for the tenant files (a fresh sub-directory is created in it).
    /// Defaults to the system temp directory; use the disk you want to measure.
    #[arg(long)]
    pub dir: Option<PathBuf>,
    /// Append the JSON result line to this file.
    #[arg(long)]
    pub jsonl: Option<PathBuf>,
    /// Free-form name of this configuration, copied into the result.
    #[arg(long, default_value = "")]
    pub label: String,
    /// Free-form description of the cargo profile, e.g. "release (opt-level z, lto)".
    #[arg(long, default_value = "unspecified")]
    pub build_label: String,
    /// Skip the fsync probe before and after the run.
    #[arg(long)]
    pub no_fsync_probe: bool,
    /// Keep the tenant files after the run.
    #[arg(long)]
    pub keep_files: bool,
}
