//! XDG config/state path resolution and atomic `0o700`/`0o600` file persistence.

use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

/// `$XDG_CONFIG_HOME/waddle`, falling back to `$HOME/.config/waddle`.
pub fn config_dir() -> io::Result<PathBuf> {
    xdg_subdir("XDG_CONFIG_HOME", ".config")
}

/// `$XDG_STATE_HOME/waddle`, falling back to `$HOME/.local/state/waddle`.
pub fn state_dir() -> io::Result<PathBuf> {
    xdg_subdir("XDG_STATE_HOME", ".local/state")
}

fn xdg_subdir(var: &str, fallback_relative: &str) -> io::Result<PathBuf> {
    if let Some(raw) = env::var_os(var) {
        let path = PathBuf::from(raw);
        if path.is_absolute() {
            return Ok(path.join("waddle"));
        }
    }
    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "HOME is unset"))?;
    Ok(home.join(fallback_relative).join("waddle"))
}

/// Ensure a directory exists with owner-only `0o700` permissions on Unix.
pub fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
}

/// Atomically write `bytes` to `path` using a unique temporary file in the same
/// directory, `sync_all`, and `rename`.
///
/// Directories are created with `0o700`; files are created with `mode` (use
/// `0o600` for sensitive per-account state, `0o644` or `0o600` for settings).
pub fn write_atomic(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::other("path has no parent directory"))?;
    ensure_private_dir(dir)?;

    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("waddle");
    let temp = dir.join(format!(".{file_name}.{}.{seq}.tmp", std::process::id()));

    let write_res = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&temp)
        .and_then(|mut file| {
            file.write_all(bytes)?;
            file.sync_all()
        });

    if let Err(err) = write_res.and_then(|()| fs::rename(&temp, path)) {
        let _ = fs::remove_file(&temp);
        return Err(err);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{ensure_private_dir, write_atomic};
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn write_atomic_sets_private_permissions_and_replaces_cleanly() {
        let dir = std::env::temp_dir().join(format!("waddle-storage-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let target = dir.join("nested").join("outbox.json");

        write_atomic(&target, b"first", 0o600).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"first");
        let dir_mode = fs::metadata(target.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        let file_mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(file_mode, 0o600);

        write_atomic(&target, b"second", 0o600).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"second");
        ensure_private_dir(&dir).unwrap();
        let _ = fs::remove_dir_all(&dir);
    }
}
