//! Scratch storage for throwaway databases (`Database::in_memory`, `sqlite::memory:`).
//!
//! Each throwaway database is a full copy of the baseline template on
//! memory-backed storage. A process that ends without dropping its handles
//! (`process::exit`, a handle held by a detached task or a static, a timeout
//! kill) leaves its directory behind, and under nextest, where every test is a
//! process, those directories fill the disk. Directories therefore live under
//! one per-process root that its owner holds an advisory lock on. The kernel
//! releases the lock however the owner ends, so the first use in any process
//! removes every root it can lock.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};

const ROOT_PREFIX: &str = "waddle-tenant-scratch-";
/// Names a root whose owner has not locked it yet, which no sweep matches.
const STAGING_PREFIX: &str = ".waddle-tenant-scratch-";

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

/// A per-process root, owned for as long as its directory stays locked.
struct ProcessRoot {
    path: PathBuf,
    _lock: File,
}

impl ProcessRoot {
    /// Create a root under `base`. It is locked before it takes a name that
    /// sweeps match, so no sweep can see a live root unlocked.
    fn create(base: &Path) -> io::Result<Self> {
        let id = uuid::Uuid::new_v4();
        let staging = base.join(format!("{STAGING_PREFIX}{id}"));
        let path = base.join(format!("{ROOT_PREFIX}{id}"));
        std::fs::create_dir(&staging)?;
        let lock = File::open(&staging)?;
        lock.try_lock()?;
        std::fs::rename(&staging, &path)?;
        Ok(Self { path, _lock: lock })
    }
}

/// Remove every per-process root under `base` whose owner is gone. Returns how
/// many were removed. A root that cannot be locked is left alone.
fn sweep_dead_roots(base: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(base) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|entry| {
            entry.file_type().is_ok_and(|kind| kind.is_dir())
                && entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.starts_with(ROOT_PREFIX))
        })
        .filter(|entry| {
            // Held until the directory is gone, so concurrent sweeps skip it.
            File::open(entry.path()).is_ok_and(|lock| {
                lock.try_lock().is_ok() && std::fs::remove_dir_all(entry.path()).is_ok()
            })
        })
        .count()
}

/// This process's scratch root, created (after sweeping dead owners' roots)
/// on first use.
pub(super) fn process_root() -> io::Result<&'static Path> {
    static ROOT: OnceLock<ProcessRoot> = OnceLock::new();
    static INIT: Mutex<()> = Mutex::new(());

    let _init = INIT.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(root) = ROOT.get() {
        return Ok(&root.path);
    }
    let base = scratch_root();
    sweep_dead_roots(&base);
    let root = ProcessRoot::create(&base)?;
    Ok(&ROOT.get_or_init(|| root).path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sweep_removes_dead_owners_and_keeps_live_and_foreign_dirs() {
        let base = tempfile::tempdir().expect("base");
        let live = ProcessRoot::create(base.path()).expect("live root");
        let dead = ProcessRoot::create(base.path()).expect("dead root");
        std::fs::create_dir_all(dead.path.join("tenant-x")).expect("mkdir");
        let dead_path = dead.path.clone();
        drop(dead); // releases the lock, as the owner's exit does
        let foreign = base.path().join("waddle-tenant-template-v1-abc");
        std::fs::create_dir(&foreign).expect("mkdir");

        assert_eq!(sweep_dead_roots(base.path()), 1);
        assert!(live.path.is_dir() && foreign.is_dir());
        assert!(!dead_path.exists());
    }

    #[test]
    fn created_root_leaves_no_staging_directory() {
        let base = tempfile::tempdir().expect("base");
        let root = ProcessRoot::create(base.path()).expect("root");
        let entries: Vec<_> = std::fs::read_dir(base.path())
            .expect("read base")
            .map(|entry| entry.expect("entry").path())
            .collect();
        assert_eq!(entries, [root.path]);
    }
}
