//! Non-secret Cloud account sidecar under the Engine store root.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use noesora_engine::Store;
use sha2::{Digest, Sha256};

use super::CloudError;

static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

pub(crate) fn account_path(store: &Store) -> PathBuf {
    store.root().join("cloud").join("account.json")
}

pub(crate) fn account_exists(store: &Store) -> bool {
    fs::metadata(account_path(store))
        .map(|metadata| metadata.is_file())
        .unwrap_or(false)
}

pub(crate) fn read_account_bytes(store: &Store) -> Result<Option<Vec<u8>>, CloudError> {
    match fs::read(account_path(store)) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(CloudError::new(
            "CLOUD_LOCAL_IO",
            "Could not read Cloud account metadata. Check permissions on the Noesora store, or run `noesora cloud connect` to rebuild it.",
        )),
    }
}

pub(crate) fn write_account_bytes(store: &Store, bytes: &[u8]) -> Result<(), CloudError> {
    write_private_bytes(&account_path(store), bytes, ".account.json")
}

/// Atomically write a 0600 file under the store, via a temporary + rename.
pub(crate) fn write_private_bytes(
    path: &Path,
    bytes: &[u8],
    tmp_prefix: &str,
) -> Result<(), CloudError> {
    let directory = path.parent().ok_or_else(|| {
        CloudError::new(
            "CLOUD_LOCAL_IO",
            "Cloud sidecar path has no parent. Check the Noesora store path and retry.",
        )
    })?;
    fs::create_dir_all(directory)
        .map_err(|_| CloudError::new("CLOUD_LOCAL_IO", "Could not create Cloud sidecar folder. Check permissions on the Noesora store and retry."))?;
    let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let temporary = directory.join(format!(
        "{tmp_prefix}.{}.{}.tmp",
        std::process::id(),
        sequence
    ));
    let write = (|| -> std::io::Result<()> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, path)?;
        Ok(())
    })();
    if let Err(error) = write {
        let _ = fs::remove_file(&temporary);
        return Err(CloudError::new(
            "CLOUD_LOCAL_IO",
            format!("Could not write Cloud sidecar file: {error}. Check permissions on the Noesora store and retry."),
        ));
    }
    Ok(())
}

pub(crate) fn remove_account(store: &Store) -> Result<bool, CloudError> {
    match fs::remove_file(account_path(store)) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err(CloudError::new(
            "CLOUD_LOCAL_IO",
            "Could not remove Cloud account metadata. Check permissions on the Noesora store and retry.",
        )),
    }
}

pub(crate) fn hash_name(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
