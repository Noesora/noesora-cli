use std::fs::{self, File, TryLockError};
use std::io;
use std::path::{Component, Path, PathBuf};

use noesora_engine::{EngineResult, IndexReport, Store, SyncOptions, SyncReport};
use noesora_engine::{PreparedRecord, ReplicaParent};
use serde::Deserialize;
use sha2::{Digest, Sha256};

// This is also held by the engine when it builds or publishes an index.
const ENGINE_LOCK: &str = ".store.lock";
const MAINTENANCE_LOCK: &str = ".maintenance.lock";
const SYNC_MAX_BYTES: u64 = 4 * 1024 * 1024;
const SYNC_MAX_FILES: usize = 20;

pub(crate) fn index_embeddings(store: &Store) -> EngineResult<IndexReport> {
    store.index_embeddings().map_err(|error| {
        if error
            .downcast_ref::<io::Error>()
            .is_some_and(|error| error.kind() == io::ErrorKind::NotFound)
            && !noesora_engine::embedding::model_status(&store.model_dir()).installed
        {
            format!(
                "The local embedding model is missing. {}",
                crate::search_fallback::EMBEDDING_SETUP
            )
            .into()
        } else {
            error
        }
    })
}

pub(crate) fn sync(store: &Store) -> EngineResult<SyncReport> {
    store.sync_with_options(SyncOptions {
        max_files: SYNC_MAX_FILES,
        max_bytes: SYNC_MAX_BYTES,
    })
}

pub(crate) fn try_begin(store: &Store) -> io::Result<Option<File>> {
    let Some(guard) = try_lock(store.root(), MAINTENANCE_LOCK)? else {
        return Ok(None);
    };
    // Don't queue behind an engine writer that was already active at entry.
    if try_lock(store.root(), ENGINE_LOCK)?.is_none() {
        return Ok(None);
    }
    Ok(Some(guard))
}

fn try_lock(root: &Path, name: &str) -> io::Result<Option<File>> {
    try_lock_with(root, name, true)
}

pub(crate) fn lock_status(store: &Store, name: &str) -> io::Result<&'static str> {
    match try_lock_with(store.root(), name, false) {
        Ok(Some(_)) => Ok("available"),
        Ok(None) => Ok("busy"),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok("absent"),
        Err(error) => Err(error),
    }
}

fn try_lock_with(root: &Path, name: &str, create: bool) -> io::Result<Option<File>> {
    let path = root.join(name);
    #[cfg(unix)]
    let file: File = {
        use rustix::fs::{open, Mode, OFlags};
        let flags = OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
        open(
            &path,
            if create {
                flags | OFlags::CREATE
            } else {
                flags
            },
            if create {
                Mode::RUSR | Mode::WUSR
            } else {
                Mode::empty()
            },
        )?
        .into()
    };
    #[cfg(not(unix))]
    let file = {
        if path.is_symlink() {
            return Err(io::Error::other("store lock must not be a symlink"));
        }
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(create)
            .truncate(false)
            .open(&path)?
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::other("store lock must be a regular file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::other("store lock must be owner-only"));
        }
    }
    // Never unlink advisory lock files: another process may hold an open handle.
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

pub(crate) fn clean_stale_indexes(store: &Store) -> io::Result<()> {
    let Some(_guard) = try_lock(store.root(), ENGINE_LOCK)? else {
        return Ok(());
    };
    for entry in fs::read_dir(store.root())? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if is_temporary_index(name) && entry.file_type()?.is_file() {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

pub(crate) fn is_temporary_index(name: &str) -> bool {
    let Some((token, suffix)) = name.strip_prefix(".index-").and_then(|s| s.split_once('.')) else {
        return false;
    };
    if !matches!(
        suffix,
        "sqlite" | "sqlite-journal" | "sqlite-wal" | "sqlite-shm"
    ) {
        return false;
    }
    let mut parts = token.split('-');
    parts.next().is_some_and(|pid| pid.parse::<u32>().is_ok())
        && (0..2).all(|_| {
            parts.next().is_some_and(|part| {
                !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
        })
        && parts.next().is_none()
}

pub(crate) fn quarantine_note(store: &Store, name: &Path) -> io::Result<PathBuf> {
    quarantine_note_if(store, name, |_| Ok(true))?
        .ok_or_else(|| io::Error::other("note not quarantined"))
}

pub(crate) fn quarantine_note_if(
    store: &Store,
    name: &Path,
    should_quarantine: impl FnOnce(&Path) -> io::Result<bool>,
) -> io::Result<Option<PathBuf>> {
    let mut components = name.components();
    if !matches!(components.next(), Some(Component::Normal(_)))
        || components.next().is_some()
        || name.extension().and_then(|s| s.to_str()) != Some("md")
    {
        return Err(io::Error::other(
            "specify a Markdown filename from records/notes, not a path",
        ));
    }
    let Some(_guard) = try_lock(store.root(), ENGINE_LOCK)? else {
        return Err(io::Error::other(
            "store is busy; retry repair after the current operation",
        ));
    };
    let original = store.root().join("records/notes").join(name);
    if !fs::symlink_metadata(&original)?.is_file() {
        return Err(io::Error::other(
            "the note to quarantine must be a regular file",
        ));
    }
    if !should_quarantine(&original)? {
        return Ok(None);
    }
    let destination = store
        .root()
        .join(format!("quarantine-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&destination)?;
    let quarantined = destination.join(name);
    if let Err(error) = fs::rename(original, &quarantined) {
        let _ = fs::remove_dir(destination);
        return Err(error);
    }
    Ok(Some(quarantined))
}

#[derive(Deserialize)]
struct RecordIdentity {
    id: String,
    #[serde(rename = "type")]
    kind: String,
    project: Option<String>,
    supersedes: Option<RecordParent>,
}

#[derive(Deserialize)]
struct RecordParent {
    id: String,
    hash: String,
}

pub(crate) fn prepare_markdown(bytes: Vec<u8>) -> Result<PreparedRecord, &'static str> {
    let source = std::str::from_utf8(&bytes).map_err(|_| "not UTF-8")?;
    let mut lines = source.split_inclusive('\n');
    let Some(opener @ ("---\n" | "---\r\n")) = lines.next() else {
        return Err("missing frontmatter opener");
    };
    let yaml_start = opener.len();
    let yaml_len = lines
        .take_while(|line| line.trim_end_matches(['\r', '\n']) != "---")
        .map(str::len)
        .sum::<usize>();
    if yaml_start + yaml_len == source.len() {
        return Err("missing frontmatter closing marker");
    }
    let identity: RecordIdentity = serde_yaml::from_str(&source[yaml_start..yaml_start + yaml_len])
        .map_err(|_| "invalid record frontmatter")?;
    let directory = match (identity.supersedes.is_some(), identity.kind.as_str()) {
        (true, "note" | "handoff") => "corrections",
        (false, "note") => "notes",
        (false, "handoff") => "handoffs",
        _ => return Err("unsupported record type"),
    };
    let relative_locator = format!("records/{directory}/{}.md", identity.id);
    let sha256 = format!("{:x}", Sha256::digest(&bytes));
    Ok(PreparedRecord {
        id: identity.id,
        kind: identity.kind,
        project: identity.project.unwrap_or_else(|| "local".to_owned()),
        relative_locator,
        sha256,
        bytes,
        parent: identity.supersedes.map(|parent| ReplicaParent {
            object_id: parent.id,
            sha256: parent.hash,
        }),
    })
}
