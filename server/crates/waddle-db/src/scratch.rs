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
    /// Create a root under `base`. It is locked under a hidden name, which no
    /// sweep matches, before it takes its own, so no sweep can see a live root
    /// unlocked.
    fn create(base: &Path) -> io::Result<Self> {
        let id = uuid::Uuid::new_v4();
        let staging = base.join(format!(".{ROOT_PREFIX}{id}"));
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
        .map(|entry| remove_if_dead(&entry.path()))
        .filter(|removed| *removed)
        .count()
}

/// Remove the per-process root at `path` unless its owner still holds the lock.
fn remove_if_dead(path: &Path) -> bool {
    let Ok(lock) = File::open(path) else {
        return false;
    };
    // Held until the directory is gone, so concurrent sweeps skip it.
    lock.try_lock().is_ok() && std::fs::remove_dir_all(path).is_ok()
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
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    use super::*;

    /// Set for a process that plays the owner of a scratch root.
    const OWNER: &str = "WADDLE_DB_SCRATCH_OWNER";
    const ROOT_LINE: &str = "scratch root: ";

    /// Not a test of its own: the process [`Owner::start`] runs. It opens a
    /// throwaway database, says where its root is, and lives until it is
    /// killed.
    #[tokio::test]
    async fn owner_process() {
        if std::env::var_os(OWNER).is_none() {
            return;
        }
        let _database = crate::Database::in_memory("owner").await.expect("database");
        println!("\n{ROOT_LINE}{}", process_root().expect("root").display());
        std::thread::sleep(Duration::from_secs(60));
    }

    /// A process that has a throwaway database open.
    struct Owner {
        process: Child,
        root: PathBuf,
    }

    impl Owner {
        fn start(temp: &Path) -> Self {
            let mut process = Command::new(std::env::current_exe().expect("test binary"))
                .args(["--exact", "scratch::tests::owner_process", "--nocapture"])
                .env(OWNER, "1")
                .env("TMPDIR", temp)
                .stdout(Stdio::piped())
                .spawn()
                .expect("start an owner");
            let root = BufReader::new(process.stdout.take().expect("stdout"))
                .lines()
                .map_while(Result::ok)
                .find_map(|line| line.strip_prefix(ROOT_LINE).map(PathBuf::from));
            let Some(root) = root else {
                panic!("the owner opened no database: {:?}", process.wait());
            };
            Self { process, root }
        }
    }

    impl Drop for Owner {
        /// Ends the process as a timeout does: it drops nothing itself.
        fn drop(&mut self) {
            let _ = self.process.kill();
            let _ = self.process.wait();
        }
    }

    #[test]
    fn a_killed_process_leaves_its_databases_to_the_next_one_to_remove() {
        let temp = tempfile::tempdir().expect("temp");
        let killed = Owner::start(temp.path());
        let killed_root = killed.root.clone();
        let live = Owner::start(temp.path());
        assert!(killed_root.is_dir(), "its owner still runs");

        drop(killed);
        let _next = Owner::start(temp.path());

        // On `/dev/shm`, which every test process shares, another one may be
        // removing it just now.
        let deadline = Instant::now() + Duration::from_secs(10);
        while killed_root.exists() {
            assert!(Instant::now() < deadline, "the dead owner's root stays");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(live.root.is_dir(), "its owner still runs");
    }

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
