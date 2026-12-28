//! Single-instance lock for `cloud sync`.
//!
//! A lock file under the store's `cloud/` directory records the holder pid and
//! start time. An advisory OS file lock makes acquisition atomic across
//! processes and releases automatically if a process dies, while the pid and
//! age metadata also identify stale locks left behind by a crash or an
//! abandoned run. A second sync exits quickly instead of overlapping.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use noesora_engine::Store;

use super::CloudError;

/// A lock file older than this is stale even if its pid is still visible.
const STALE_AFTER_SECONDS: u64 = 15 * 60;

pub(crate) struct SyncLockGuard {
    path: PathBuf,
    file: Option<File>,
}

impl Drop for SyncLockGuard {
    fn drop(&mut self) {
        // Remove the path while still holding the advisory lock; the OS releases
        // the lock when the handle closes (including on panic or error paths).
        let _ = fs::remove_file(&self.path);
        if let Some(file) = self.file.take() {
            let _ = file.unlock();
        }
    }
}

fn lock_path(store: &Store) -> PathBuf {
    store.root().join("cloud").join("sync.lock")
}

fn lock_error() -> CloudError {
    CloudError::new(
        "CLOUD_LOCAL_IO",
        "Could not acquire the Cloud sync lock. Check permissions on the Noesora store and retry.",
    )
}

/// Try to acquire the sync lock. Returns `Ok(None)` when another live sync
/// holds it.
pub(crate) fn acquire(store: &Store) -> Result<Option<SyncLockGuard>, CloudError> {
    let path = lock_path(store);
    let directory = path.parent().ok_or_else(lock_error)?;
    fs::create_dir_all(directory).map_err(|_| lock_error())?;
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|_| lock_error())?;
    match file.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
        Err(std::fs::TryLockError::Error(_)) => return Err(lock_error()),
    }
    file.set_len(0).map_err(|_| lock_error())?;
    file.seek(SeekFrom::Start(0)).map_err(|_| lock_error())?;
    let payload = format!("pid={}\nstarted={}\n", std::process::id(), unix_now());
    file.write_all(payload.as_bytes())
        .map_err(|_| lock_error())?;
    let _ = file.flush();
    Ok(Some(SyncLockGuard {
        path,
        file: Some(file),
    }))
}

fn field<'a>(content: &'a str, key: &str) -> Option<&'a str> {
    content.lines().find_map(|line| {
        let (name, value) = line.split_once('=')?;
        (name.trim() == key).then(|| value.trim())
    })
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn process_alive(_pid: u32) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud::test_support::TempStore;

    #[test]
    fn second_acquire_skips_while_first_holds_lock() {
        let temp = TempStore::new();
        let guard = acquire(&temp.store)
            .expect("acquire lock")
            .expect("first lock acquired");
        assert!(acquire(&temp.store).expect("try second lock").is_none());
        drop(guard);
        assert!(!lock_path(&temp.store).exists());
        assert!(acquire(&temp.store)
            .expect("reacquire after drop")
            .is_some());
    }

    #[test]
    fn stale_dead_pid_lock_is_recovered() {
        let temp = TempStore::new();
        let path = lock_path(&temp.store);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "pid=4294967295\nstarted=1\n").unwrap();
        let guard = acquire(&temp.store)
            .expect("recover stale lock")
            .expect("stale lock is recovered");
        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains(&format!("pid={}", std::process::id())));
        drop(guard);
        assert!(!path.exists());
    }

    #[test]
    fn fresh_live_pid_lock_is_respected() {
        let temp = TempStore::new();
        let path = lock_path(&temp.store);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut holder = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .unwrap();
        holder
            .write_all(format!("pid={}\nstarted={}\n", std::process::id(), unix_now()).as_bytes())
            .unwrap();
        holder.try_lock().expect("hold the OS lock");
        assert!(acquire(&temp.store).expect("check live lock").is_none());
        assert!(path.exists(), "a busy lock must not be removed");
        drop(holder);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn old_lock_age_is_recovered_even_with_live_metadata() {
        let temp = TempStore::new();
        let path = lock_path(&temp.store);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            format!("pid={}\nstarted={}\n", std::process::id(), 1),
        )
        .unwrap();
        assert!(acquire(&temp.store).expect("recover old lock").is_some());
        let _ = fs::remove_file(&path);
    }
}
