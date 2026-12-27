//! Read-only discovery of known coding-tool session roots.
//!
//! Discovery never writes to the coding tools' own files: it scans the
//! well-known session locations for each supported client, counts the
//! `.jsonl` transcripts it finds, and reports which roots are already
//! configured. Only roots the user enables (explicitly with `source add`, or
//! through `source discover` without `--dry-run`) are ever imported by
//! [`Store::sync`]; disabled roots stay disabled across re-discovery.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use noesora_engine::{Client, SourceConfig, Store};
use serde::Serialize;

/// A well-known session location for one supported coding tool.
pub(crate) struct Candidate {
    pub client: Client,
    pub path: PathBuf,
    /// Whether the engine can parse this client's native transcript format.
    /// Roots for clients without native parsing are reported but never
    /// auto-enabled; their history needs Noesora managed-run capture.
    pub native: bool,
}

/// One discovered session root, matched against the configured sources.
#[derive(Serialize)]
pub(crate) struct DiscoveredSource {
    pub client: String,
    pub path: PathBuf,
    pub session_files: usize,
    pub native_format: bool,
    /// `new`, `enabled`, `disabled`, or `unsupported`.
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

/// Known session roots for every supported client, relative to `home`.
///
/// `env` supplies optional overrides (`CLAUDE_CONFIG_DIR`, `CODEX_HOME`,
/// `XDG_DATA_HOME`) so tests can inject a controlled environment.
pub(crate) fn known_candidates(
    home: &Path,
    env: &dyn Fn(&str) -> Option<OsString>,
) -> Vec<Candidate> {
    let dir_var = |name: &str| {
        env(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    let data_home = dir_var("XDG_DATA_HOME").unwrap_or_else(|| home.join(".local").join("share"));
    let claude_home = dir_var("CLAUDE_CONFIG_DIR").unwrap_or_else(|| home.join(".claude"));
    let codex_home = dir_var("CODEX_HOME").unwrap_or_else(|| home.join(".codex"));
    vec![
        Candidate {
            client: Client::Omp,
            path: home.join(".omp").join("agent").join("sessions"),
            native: true,
        },
        Candidate {
            client: Client::ClaudeCode,
            path: claude_home.join("projects"),
            native: true,
        },
        Candidate {
            client: Client::Codex,
            path: codex_home.join("sessions"),
            native: true,
        },
        Candidate {
            client: Client::Grok,
            path: home.join(".grok").join("sessions"),
            native: false,
        },
        Candidate {
            client: Client::OpenCode,
            path: data_home.join("opencode").join("storage").join("session"),
            native: false,
        },
        Candidate {
            client: Client::Cursor,
            path: home.join(".cursor-agent"),
            native: false,
        },
    ]
}

/// The user home directory used for discovery, if the environment provides one.
pub(crate) fn discovery_home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE").filter(|value| !value.is_empty()))
        .map(PathBuf::from)
}

/// Scan the known session locations and classify each root that exists and
/// holds at least one `.jsonl` transcript. Read-only: nothing is created,
/// enabled, or imported here.
pub(crate) fn discover(store: &Store, home: &Path) -> Result<Vec<DiscoveredSource>, String> {
    let configured = store.sources().map_err(|error| error.to_string())?;
    let mut discovered = Vec::new();
    for candidate in known_candidates(home, &|name| std::env::var_os(name)) {
        if !candidate.path.is_dir() {
            continue;
        }
        let session_files = count_session_files(&candidate.path);
        if session_files == 0 {
            continue;
        }
        let canonical =
            fs::canonicalize(&candidate.path).unwrap_or_else(|_| candidate.path.clone());
        let existing = configured.iter().find(|source| {
            source.client == candidate.client
                && (source.path == candidate.path || source.path == canonical)
        });
        let (state, id) = match existing {
            Some(source) if source.enabled => ("enabled", Some(source.id.clone())),
            Some(source) => ("disabled", Some(source.id.clone())),
            None if candidate.native => ("new", None),
            None => ("unsupported", None),
        };
        discovered.push(DiscoveredSource {
            client: candidate.client.as_str().to_owned(),
            path: candidate.path,
            session_files,
            native_format: candidate.native,
            state,
            id,
        });
    }
    Ok(discovered)
}

/// Enable every discovered root that is `new` (native format, not yet
/// configured). Already-enabled and user-disabled roots are left untouched,
/// so explicit enable/disable control always wins over discovery.
pub(crate) fn enable_new(
    store: &Store,
    discovered: &[DiscoveredSource],
) -> (Vec<SourceConfig>, Vec<String>) {
    let mut enabled = Vec::new();
    let mut errors = Vec::new();
    for source in discovered.iter().filter(|source| source.state == "new") {
        let Ok(client) = source.client.parse::<Client>() else {
            errors.push(format!("{}: unknown client", source.path.display()));
            continue;
        };
        match store.add_source(client, &source.path) {
            Ok(config) => enabled.push(config),
            Err(error) => errors.push(format!("{}: {error}", source.path.display())),
        }
    }
    (enabled, errors)
}

/// Flip the `enabled` flag of one configured source root in place, holding
/// the same store lock the engine uses so concurrent syncs stay consistent.
pub(crate) fn set_source_enabled(
    store: &Store,
    id: &str,
    enabled: bool,
) -> Result<SourceConfig, String> {
    if id.is_empty()
        || !id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
    {
        return Err(format!("invalid source id {id:?}"));
    }
    let manifest = store.root().join("sources").join(format!("{id}.json"));
    if !manifest.is_file() {
        return Err(format!(
            "no source with id {id}; run `noesora source list` for configured ids"
        ));
    }
    let lock_path = store.root().join(".store.lock");
    let lock_file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|error| format!("could not open the store lock: {error}"))?;
    lock_file
        .lock()
        .map_err(|error| format!("could not take the store lock: {error}"))?;
    let raw = fs::read(&manifest).map_err(|error| format!("could not read {id}: {error}"))?;
    let mut source: SourceConfig = serde_json::from_slice(&raw)
        .map_err(|error| format!("source manifest {id} is corrupt: {error}"))?;
    source.enabled = enabled;
    fs::write(
        &manifest,
        serde_json::to_vec(&source).expect("source manifest serializes"),
    )
    .map_err(|error| format!("could not write {id}: {error}"))?;
    Ok(source)
}

/// Count `.jsonl` files under `root`, skipping symlinks (the engine refuses
/// symlinked sources) and never following directories out of the root.
fn count_session_files(root: &Path) -> usize {
    let mut count = 0usize;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_symlink() {
                continue;
            }
            let path = entry.path();
            if kind.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|ext| ext == "jsonl") {
                count += 1;
            }
        }
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_none(_: &str) -> Option<OsString> {
        None
    }

    #[test]
    fn candidates_cover_known_client_locations() {
        let home = Path::new("/Users/dev");
        let candidates = known_candidates(home, &env_none);
        let paths: Vec<(Client, PathBuf)> = candidates
            .iter()
            .map(|candidate| (candidate.client, candidate.path.clone()))
            .collect();
        assert!(paths.contains(&(Client::Omp, home.join(".omp/agent/sessions"))));
        assert!(paths.contains(&(Client::ClaudeCode, home.join(".claude/projects"))));
        assert!(paths.contains(&(Client::Codex, home.join(".codex/sessions"))));
        assert!(paths.contains(&(Client::Grok, home.join(".grok/sessions"))));
        assert!(paths.contains(&(
            Client::OpenCode,
            home.join(".local/share/opencode/storage/session")
        )));
        assert!(paths.contains(&(Client::Cursor, home.join(".cursor-agent"))));
    }

    #[test]
    fn candidates_honor_tool_environment_overrides() {
        let home = Path::new("/Users/dev");
        let candidates = known_candidates(home, &|name| match name {
            "CLAUDE_CONFIG_DIR" => Some(OsString::from("/custom/claude")),
            "CODEX_HOME" => Some(OsString::from("/custom/codex")),
            "XDG_DATA_HOME" => Some(OsString::from("/custom/data")),
            _ => None,
        });
        let paths: Vec<(Client, PathBuf)> = candidates
            .iter()
            .map(|candidate| (candidate.client, candidate.path.clone()))
            .collect();
        assert!(paths.contains(&(Client::ClaudeCode, PathBuf::from("/custom/claude/projects"))));
        assert!(paths.contains(&(Client::Codex, PathBuf::from("/custom/codex/sessions"))));
        assert!(paths.contains(&(
            Client::OpenCode,
            PathBuf::from("/custom/data/opencode/storage/session")
        )));
    }

    #[test]
    fn counting_skips_symlinks_and_other_extensions() {
        let root = std::env::temp_dir().join(format!(
            "noesora-count-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(root.join("nested")).unwrap();
        fs::write(root.join("a.jsonl"), b"{}").unwrap();
        fs::write(root.join("nested/b.jsonl"), b"{}").unwrap();
        fs::write(root.join("notes.md"), b"skip me").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("a.jsonl"), root.join("link.jsonl")).unwrap();
        assert_eq!(count_session_files(&root), 2);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn enable_rejects_ids_that_are_not_plain_names() {
        let fixture = std::env::temp_dir().join(format!(
            "noesora-idcheck-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = Store::open(&fixture).unwrap();
        for id in ["../escape", "a/b", "", "id.json"] {
            assert!(
                set_source_enabled(&store, id, true).is_err(),
                "{id:?} must be rejected"
            );
        }
        let missing = set_source_enabled(&store, "source-omp-deadbeef", true);
        assert!(missing.unwrap_err().contains("no source with id"));
        fs::remove_dir_all(&fixture).unwrap();
    }
}
