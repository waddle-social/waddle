//! Facts about the machine and the disk, and the PRAGMAs in effect.

use std::fs::{self, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;
use std::time::Instant;

use serde_json::{json, Value};
use waddle_tenancy::{TenantDb, TenantValue};

use crate::stats::Sorted;

pub fn load_average() -> Value {
    let raw = fs::read_to_string("/proc/loadavg").unwrap_or_default();
    let parts: Vec<f64> = raw
        .split_whitespace()
        .take(3)
        .filter_map(|p| p.parse().ok())
        .collect();
    json!({"1m": parts.first(), "5m": parts.get(1), "15m": parts.get(2)})
}

fn first_line_value(path: &str, key: &str) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    raw.lines()
        .find(|l| l.starts_with(key))
        .and_then(|l| l.split_once(':'))
        .map(|(_, v)| v.trim().to_owned())
}

pub fn environment(build_label: &str) -> Value {
    json!({
        "cpus": std::thread::available_parallelism().map(usize::from).ok(),
        "cpu_model": first_line_value("/proc/cpuinfo", "model name"),
        "mem_total": first_line_value("/proc/meminfo", "MemTotal"),
        "kernel": fs::read_to_string("/proc/sys/kernel/osrelease").ok().map(|s| s.trim().to_owned()),
        "build": {
            "label": build_label,
            "opt_level": env!("BENCH_OPT_LEVEL"),
            "cargo_profile_kind": env!("BENCH_CARGO_PROFILE"),
            "debug_assertions": cfg!(debug_assertions),
        },
    })
}

/// Cost of `fdatasync` on the disk that holds `dir`: a 4 KiB overwrite of the
/// same block and a 4 KiB append, each followed by `sync_data`.
pub fn fsync_probe(dir: &Path, samples: usize) -> Value {
    let path = dir.join("fsync-probe.bin");
    let result = (|| -> std::io::Result<Value> {
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&path)?;
        let block = vec![0xA5_u8; 4096];
        file.write_all(&block)?;
        file.sync_all()?;
        let mut overwrite = Vec::with_capacity(samples);
        for _ in 0..samples {
            file.seek(SeekFrom::Start(0))?;
            let start = Instant::now();
            file.write_all(&block)?;
            file.sync_data()?;
            overwrite.push(u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX));
        }
        file.seek(SeekFrom::End(0))?;
        let mut append = Vec::with_capacity(samples);
        for _ in 0..samples {
            let start = Instant::now();
            file.write_all(&block)?;
            file.sync_data()?;
            append.push(u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX));
        }
        let describe = |v: Vec<u64>| {
            let s = Sorted::new(v);
            json!({
                "n": s.len(),
                "p50_ms": s.percentile_ms(50.0),
                "p95_ms": s.percentile_ms(95.0),
                "p99_ms": s.percentile_ms(99.0),
                "max_ms": s.max_ms(),
            })
        };
        Ok(json!({"overwrite_4k": describe(overwrite), "append_4k": describe(append)}))
    })();
    let _ = fs::remove_file(&path);
    result.unwrap_or_else(|e| json!({"error": e.to_string()}))
}

/// The PRAGMAs of the writer connection of `db`, read through the real
/// owner thread.
pub async fn pragmas(db: &TenantDb) -> Value {
    let mut out = serde_json::Map::new();
    for name in [
        "journal_mode",
        "synchronous",
        "page_size",
        "cache_size",
        "foreign_keys",
        "busy_timeout",
        "wal_autocheckpoint",
        "page_count",
    ] {
        let value = match db
            .query(format!("PRAGMA {name}"), Vec::<TenantValue>::new())
            .await
        {
            Ok(rows) => match rows.first().and_then(|r| r.value(0)) {
                Some(TenantValue::Integer(i)) => json!(i),
                Some(TenantValue::Text(t)) => json!(t),
                Some(other) => json!(format!("{other:?}")),
                None => json!("no row"),
            },
            Err(e) => json!(format!("error: {e}")),
        };
        out.insert(name.to_owned(), value);
    }
    Value::Object(out)
}
