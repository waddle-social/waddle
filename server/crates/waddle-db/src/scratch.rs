//! Scratch storage for throwaway databases (`Database::in_memory`, `sqlite::memory:`).
//!
//! Each throwaway database is a full copy of the baseline template on
//! memory-backed storage. A process that ends without dropping its handles
//! (`process::exit`, a handle held by a detached task or a static, a timeout
//! kill) used to leave its directory behind for good, and under nextest, where
//! every test is a process, those directories filled `/dev/shm`. Directories now
//! live under one per-process root named after the owner's pid and start time,
//! and the first use in any process removes the roots of owners that are gone.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const ROOT_PREFIX: &str = "waddle-tenant-proc-";

/// Where throwaway databases live: memory-backed storage where the platform
/// has it, so a "memory" database costs no disk writes or syncs.
pub(super) fn scratch_root() -> PathBuf {
    let shm = Path::new("/dev/shm");
    if shm.is_dir() {
        shm.to_path_buf()
    } else {
        std::env::temp_dir()
    }
}

/// Start time of `pid` in clock ticks since boot (`/proc/<pid>/stat` field 22),
/// which tells a live owner from a later process that reused its pid.
fn start_ticks(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name (field 2) may contain spaces; fields resume after `)`.
    let rest = &stat[stat.rfind(')')? + 1..];
    rest.split_whitespace().nth(19)?.parse().ok()
}

fn root_name(pid: u32, start: u64) -> String {
    format!("{ROOT_PREFIX}{pid}-{start}")
}

/// Parse `waddle-tenant-proc-<pid>-<start>` back into its owner.
fn parse_root_name(name: &str) -> Option<(u32, u64)> {
    let (pid, start) = name.strip_prefix(ROOT_PREFIX)?.split_once('-')?;
    Some((pid.parse().ok()?, start.parse().ok()?))
}

/// Remove every per-process root under `root` whose owner is gone. Returns how
/// many were removed. Without `/proc` nothing can be proven dead, so nothing
/// is removed.
fn sweep_dead_roots(root: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(root) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let Some((pid, start)) = entry.file_name().to_str().and_then(parse_root_name) else {
            continue;
        };
        if !Path::new("/proc/self/stat").is_file() || start_ticks(pid) == Some(start) {
            continue;
        }
        if std::fs::remove_dir_all(entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// This process's scratch root, created (after sweeping dead owners' roots)
/// on first use.
pub(super) fn process_root() -> std::io::Result<&'static Path> {
    static ROOT: OnceLock<PathBuf> = OnceLock::new();
    if let Some(root) = ROOT.get() {
        return Ok(root);
    }
    let base = scratch_root();
    sweep_dead_roots(&base);
    let pid = std::process::id();
    let dir = base.join(root_name(pid, start_ticks(pid).unwrap_or(0)));
    std::fs::create_dir_all(&dir)?;
    Ok(ROOT.get_or_init(|| dir))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_names_round_trip() {
        assert_eq!(parse_root_name(&root_name(42, 9001)), Some((42, 9001)));
        assert_eq!(parse_root_name("waddle-tenant-AbC123"), None);
        assert_eq!(parse_root_name("waddle-tenant-proc-x-1"), None);
    }

    #[test]
    fn sweep_removes_dead_owners_and_keeps_live_and_foreign_dirs() {
        let base = tempfile::tempdir().expect("base");
        let pid = std::process::id();
        let Some(start) = start_ticks(pid) else {
            return; // no /proc: nothing can be proven dead
        };
        let live = base.path().join(root_name(pid, start));
        let reused_pid = base.path().join(root_name(pid, start + 1));
        let dead = base.path().join(root_name(u32::MAX - 1, 7));
        let foreign = base.path().join("waddle-tenant-template-v1-abc");
        for dir in [&live, &reused_pid, &dead, &foreign] {
            std::fs::create_dir_all(dir.join("x")).expect("mkdir");
        }
        assert_eq!(sweep_dead_roots(base.path()), 2);
        assert!(live.is_dir() && foreign.is_dir());
        assert!(!dead.exists() && !reused_pid.exists());
    }
}
