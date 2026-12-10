//! Writer acknowledgement-latency benchmark for `waddle-tenancy`.
//!
//! See README.md. This binary is a manual measurement tool; no CI job runs it.

mod cli;
mod fixture;
mod load;
mod shape;
mod stats;
mod sysinfo;

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::process::ExitCode;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use clap::Parser;
use serde_json::{json, Value};

use crate::cli::{Args, LoadMode};
use crate::load::{run_load, LoadConfig, LoadPlan, Role, Tenant, Window};
use crate::stats::{summarise, GroupSummary, TenantResult};

fn main() -> ExitCode {
    let args = Args::parse();
    if args.tenants == 0 || args.duration_secs == 0 || args.seed_rows < 2 {
        eprintln!("--tenants and --duration-secs must be at least 1 and --seed-rows at least 2");
        return ExitCode::from(2);
    }
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(args.worker_threads.max(1))
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("cannot start the runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(execute(&args)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("error: {message}");
            ExitCode::FAILURE
        }
    }
}

fn roles(args: &Args) -> Vec<Role> {
    (0..args.tenants)
        .map(|i| {
            if args.hot_tenant && i == 0 {
                Role::Closed(args.producers)
            } else if args.hot_tenant {
                Role::Open(args.rate)
            } else {
                match args.load {
                    LoadMode::Open => Role::Open(args.rate),
                    LoadMode::Closed => Role::Closed(args.producers),
                }
            }
        })
        .collect()
}

async fn execute(args: &Args) -> Result<(), String> {
    let root = create_root(args)?;

    let fsync_before = (!args.no_fsync_probe).then(|| {
        let mut probe = sysinfo::fsync_probe(&root, 1000);
        if args.tenants > 1 {
            let parallel = sysinfo::parallel_fsync_probe(&root, args.tenants.min(64), 30);
            if let Some(map) = probe.as_object_mut() {
                map.insert("parallel_append_128k".to_owned(), parallel);
            }
        }
        probe
    });
    let load_start = sysinfo::load_average();
    let dbs = fixture::open_tenants(args, &root)
        .await
        .map_err(|e| format!("opening tenants: {e}"))?;
    let pragmas = match dbs.first() {
        Some(db) => sysinfo::pragmas(db).await,
        None => Value::Null,
    };

    let warmup = Duration::from_secs(args.warmup_secs);
    let duration = Duration::from_secs(args.duration_secs);
    let begin = Instant::now() + Duration::from_millis(200);
    let window = Window {
        start: begin + warmup,
        end: begin + warmup + duration,
    };
    let plans: Vec<LoadPlan> = dbs
        .iter()
        .cloned()
        .zip(roles(args))
        .enumerate()
        .map(|(i, (db, role))| LoadPlan {
            tenant: Tenant::new(
                i,
                db,
                args.shape,
                args.seed_rows,
                Window {
                    start: window.start,
                    end: window.end,
                },
            ),
            role,
        })
        .collect();
    let cfg = LoadConfig {
        seed: args.seed,
        max_inflight: args.max_inflight,
        drain: Duration::from_secs(args.drain_secs),
    };
    let wall_start = SystemTime::now();
    let results = run_load(plans, &cfg, &window).await;
    let load_end = sysinfo::load_average();
    let fsync_after = (!args.no_fsync_probe).then(|| sysinfo::fsync_probe(&root, 1000));

    let window_secs = duration.as_secs_f64();
    let all: Vec<&TenantResult> = results.iter().collect();
    let mut groups: Vec<GroupSummary> = Vec::new();
    if args.hot_tenant {
        let hot: Vec<&TenantResult> = results.iter().filter(|r| r.tenant == 0).collect();
        let cold: Vec<&TenantResult> = results.iter().filter(|r| r.tenant != 0).collect();
        groups.push(summarise("hot", &hot, window_secs));
        if !cold.is_empty() {
            groups.push(summarise("cold", &cold, window_secs));
        }
    } else {
        groups.push(summarise("all", &all, window_secs));
    }

    print_table(args, &groups);
    let record = json!({
        "tool": "waddle-writer-latency",
        "label": args.label,
        "unix_time": wall_start.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
        "config": config_json(args),
        "environment": sysinfo::environment(&args.build_label),
        "data_dir": root.display().to_string(),
        "load_average": {"before": load_start, "after": load_end},
        "fsync_probe": {"before": fsync_before, "after": fsync_after},
        "pragmas": pragmas,
        "groups": groups.iter().map(|g| (g.name.to_owned(), g.to_json())).collect::<serde_json::Map<_, _>>(),
    });
    let line = record.to_string();
    if let Some(path) = &args.jsonl {
        append_line(path, &line)?;
    }
    if groups.iter().any(|g| g.errors > 0) {
        for g in &groups {
            if let Some(e) = &g.first_error {
                eprintln!("first error in group {}: {e}", g.name);
            }
        }
    }

    for db in dbs {
        let _ = db.close().await;
    }
    if !args.keep_files {
        remove_root(&root);
    }
    Ok(())
}

// Setup and result files are touched before the load starts and after it
// ends, so plain blocking file calls in these helpers disturb no measurement.

fn create_root(args: &Args) -> Result<std::path::PathBuf, String> {
    let base = args.dir.clone().unwrap_or_else(std::env::temp_dir);
    let root = base.join(format!("waddle-writer-latency-{}", std::process::id()));
    fs::create_dir_all(&root).map_err(|e| format!("creating {}: {e}", root.display()))?;
    Ok(root)
}

fn append_line(path: &std::path::Path, line: &str) -> Result<(), String> {
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| format!("opening {}: {e}", path.display()))?;
    writeln!(file, "{line}").map_err(|e| format!("writing {}: {e}", path.display()))
}

fn remove_root(root: &std::path::Path) {
    let _ = fs::remove_dir_all(root);
}

fn config_json(args: &Args) -> Value {
    json!({
        "load": args.load.name(),
        "shape": args.shape.name(),
        "statements_per_message": args.shape.statement_count(),
        "rate_per_tenant": args.rate,
        "producers": args.producers,
        "tenants": args.tenants,
        "hot_tenant": args.hot_tenant,
        "warmup_secs": args.warmup_secs,
        "duration_secs": args.duration_secs,
        "group_commit_max": args.group_commit_max,
        "group_commit_budget_ms": args.group_commit_budget_ms,
        "max_inflight": args.max_inflight,
        "seed": args.seed,
        "seed_rows": args.seed_rows,
        "worker_threads": args.worker_threads,
    })
}

fn ms(v: Option<f64>) -> String {
    v.map_or_else(|| "-".to_owned(), |x| format!("{x:.1}"))
}

fn print_table(args: &Args, groups: &[GroupSummary]) {
    println!(
        "{:<18} {:<5} {:<6} {:>4} {:>3} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>6} {:>8} {:>6} {:>5} {:>4}",
        "label", "shape", "group", "ten", "cap", "offered", "msg/s", "p50ms", "p95ms", "p99ms",
        "maxms", "batch", "commits", "hit%", "shed", "err"
    );
    for g in groups {
        println!(
            "{:<18} {:<5} {:<6} {:>4} {:>3} {:>8} {:>8.1} {:>8} {:>8} {:>8} {:>8} {:>6} {:>8} {:>6} {:>5} {:>4}",
            args.label,
            args.shape.name(),
            g.name,
            g.tenants,
            args.group_commit_max,
            g.offered,
            g.throughput,
            ms(g.p50),
            ms(g.p95),
            ms(g.p99),
            ms(g.max),
            g.engine.mean_batch().map_or_else(|| "-".to_owned(), |b| format!("{b:.2}")),
            g.engine.commits,
            g.engine
                .cache_hit_rate()
                .map_or_else(|| "-".to_owned(), |h| format!("{:.1}", h * 100.0)),
            g.shed,
            g.errors,
        );
        if let Some([lo, mid, hi]) = g.tenant_p99 {
            if g.tenants > 1 {
                println!(
                    "{:<18} per-tenant p99 ms: min {lo:.1} median {mid:.1} max {hi:.1}",
                    ""
                );
            }
        }
    }
}
