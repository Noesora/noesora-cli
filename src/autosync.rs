//! Background local autosync: periodically import enabled source roots and
//! build embeddings so memory stays current without a manual `noesora sync`.
//!
//! A macOS LaunchAgent runs `noesora --json autosync tick` on an interval.
//! Each tick stays entirely local (engine sync + embedding index); uploading
//! to the personal Cloud remains the job of `noesora cloud sync`, which paces
//! its writes (200ms by default) so the Atlas oplog is never burst.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command as ProcessCommand;

use noesora_engine::{ImportReport, Store};
#[cfg(unix)]
use rustix::fs::{self as unix_fs, Mode, OFlags};
use serde::Serialize;
use sha2::{Digest, Sha256};

const AUTOSYNC_LABEL: &str = "xyz.noesora.autosync";
pub(crate) const AUTOSYNC_INTERVAL_SECONDS: u64 = 60;
pub(crate) const MIN_INTERVAL_SECONDS: u64 = 10;
pub(crate) const MAX_INTERVAL_SECONDS: u64 = 86_400;

/// Result of one autosync pass: engine sync plus the embedding index build.
#[derive(Serialize)]
pub(crate) struct TickReport {
    pub imports: Vec<ImportReport>,
    pub errors: Vec<String>,
    pub deferred_files: usize,
    pub deferred_bytes: u64,
    pub complete: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub indexed: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remaining: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub embedding_error: Option<String>,
}

/// Run one autosync pass now: import every enabled source root, then build
/// pending embeddings. An indexing error is returned alongside the imports.
pub(crate) fn tick(store: &Store) -> Result<TickReport, String> {
    crate::progress::stage("autosync", "running local autosync pass");
    crate::progress::stage("sync", "importing enabled sources");
    let sync = match crate::maintenance::sync(store) {
        Ok(sync) => {
            crate::progress::finish(
                "sync",
                format!(
                    "{} import(s), {} error(s)",
                    sync.imports.len(),
                    sync.errors.len()
                ),
            );
            sync
        }
        Err(error) => {
            crate::progress::finish("sync", "failed");
            return Err(error.to_string());
        }
    };
    let mut report = TickReport {
        imports: sync.imports,
        errors: sync.errors,
        deferred_files: sync.deferred_files,
        deferred_bytes: sync.deferred_bytes,
        complete: sync.complete,
        indexed: None,
        remaining: None,
        embedding_error: None,
    };
    crate::progress::stage("index", "building pending embeddings");
    match crate::maintenance::index_embeddings(store) {
        Ok(index) => {
            crate::progress::finish(
                "index",
                format!("{} indexed, {} remaining", index.indexed, index.remaining),
            );
            report.indexed = Some(index.indexed);
            report.remaining = Some(index.remaining);
        }
        Err(error) => {
            crate::progress::finish("index", "failed");
            report.embedding_error = Some(error.to_string());
        }
    }
    crate::progress::finish(
        "autosync",
        format!(
            "{} import(s), {} error(s)",
            report.imports.len(),
            report.errors.len()
        ),
    );
    Ok(report)
}

#[derive(Serialize)]
pub(crate) struct AutosyncState {
    pub enabled: bool,
    pub loaded: bool,
    pub label: String,
    pub interval_seconds: u64,
    pub plist_path: PathBuf,
    pub log_path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub configuration_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_log_line: Option<String>,
}

pub(crate) fn install(store: &Store, interval: u64) -> Result<AutosyncState, String> {
    let label = label(store);
    let plist = plist_path(&label)?;
    let log_path = log_path(store, &label);
    let binary = binary_path()?;
    let contents = plist_contents(&binary, store_home(store), &label, &log_path, interval)?;
    ensure_private_log(&log_path)
        .map_err(|err| format!("could not prepare the autosync log: {err}"))?;
    write_plist(&plist, &contents)
        .map_err(|err| format!("could not write the autosync LaunchAgent plist: {err}"))?;
    let _ = ProcessCommand::new("launchctl")
        .args(["unload", "-w"])
        .arg(&plist)
        .status();
    let output = ProcessCommand::new("launchctl")
        .args(["load", "-w"])
        .arg(&plist)
        .output()
        .map_err(|_| {
            "could not run launchctl; background autosync is supported on macOS only".to_owned()
        })?;
    if !output.status.success() {
        return Err("launchctl could not load the autosync job".to_owned());
    }
    Ok(AutosyncState {
        enabled: true,
        loaded: true,
        label,
        interval_seconds: interval,
        plist_path: plist,
        log_path,
        configuration_error: None,
        last_log_line: None,
    })
}

pub(crate) fn uninstall(store: &Store) -> Result<bool, String> {
    let label = label(store);
    let plist = plist_path(&label)?;
    match fs::remove_file(&plist) {
        Ok(()) => {
            // A copied or edited plist may name a different store's job.
            let _ = ProcessCommand::new("launchctl")
                .args(["remove", &label])
                .status();
            Ok(true)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err("could not remove the autosync LaunchAgent plist".to_owned()),
    }
}

pub(crate) fn state(store: &Store) -> Result<AutosyncState, String> {
    let label = label(store);
    let plist = plist_path(&label)?;
    let log_path = log_path(store, &label);
    let (interval, configuration_error) = match fs::symlink_metadata(&plist) {
        Ok(metadata) if metadata.is_file() => {
            let text = fs::read_to_string(&plist)
                .map_err(|err| format!("Could not read the autosync plist: {err}"))?;
            match verified_interval(&text, &binary_path()?, store_home(store), &label, &log_path) {
                Some(interval) => (Some(interval), None),
                None => (None, Some(invalid_configuration())),
            }
        }
        Ok(_) => (None, Some(invalid_configuration())),
        Err(err) if err.kind() == io::ErrorKind::NotFound => (None, None),
        Err(err) => return Err(format!("Could not inspect the autosync plist: {err}")),
    };
    let enabled = interval.is_some();
    let loaded = enabled
        && ProcessCommand::new("launchctl")
            .args(["list", &label])
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false);
    let last_log_line = last_log_line(&log_path);
    Ok(AutosyncState {
        enabled,
        loaded,
        label,
        interval_seconds: interval.unwrap_or(AUTOSYNC_INTERVAL_SECONDS),
        plist_path: plist,
        log_path,
        configuration_error,
        last_log_line,
    })
}

fn invalid_configuration() -> String {
    "The installed plist does not match this store. Run `noesora autosync enable` to reinstall it."
        .to_owned()
}

fn binary_path() -> Result<PathBuf, String> {
    std::env::current_exe()
        .map_err(|_| "could not resolve the current noesora binary path".to_owned())
}

fn store_home(store: &Store) -> &Path {
    store
        .root()
        .parent()
        .expect("store is rooted in NOESORA_HOME")
}

fn label(store: &Store) -> String {
    let digest = Sha256::digest(store_home(store).as_os_str().as_encoded_bytes());
    format!("{AUTOSYNC_LABEL}.{digest:x}")
}

fn home_dir() -> Result<PathBuf, String> {
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| "HOME is not set, so the autosync LaunchAgent path is unknown".to_owned())
}

fn plist_path(label: &str) -> Result<PathBuf, String> {
    Ok(home_dir()?
        .join("Library")
        .join("LaunchAgents")
        .join(format!("{label}.plist")))
}

fn log_path(store: &Store, label: &str) -> PathBuf {
    store_home(store).join("logs").join(format!("{label}.log"))
}

fn create_parent(path: &Path) -> io::Result<&Path> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "autosync path has no parent")
        })?;
    fs::create_dir_all(parent)?;
    Ok(parent)
}

#[cfg(unix)]
fn open_parent(path: &Path) -> io::Result<fs::File> {
    let parent = create_parent(path)?;
    let directory = unix_fs::open(
        parent,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    Ok(directory.into())
}

#[cfg(unix)]
fn open_autosync_file(
    parent: &fs::File,
    path: &Path,
    flags: OFlags,
    mode: Mode,
) -> io::Result<fs::File> {
    let name = path.file_name().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "autosync path has no filename")
    })?;
    let file = unix_fs::openat(
        parent,
        name,
        flags | OFlags::WRONLY | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        mode,
    )?;
    Ok(file.into())
}

#[cfg(not(unix))]
fn check_autosync_path(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_symlink() => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "autosync path is a symlink",
        )),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

pub(crate) fn write_plist(path: &Path, contents: &str) -> io::Result<()> {
    #[cfg(unix)]
    let mut file = open_autosync_file(
        &open_parent(path)?,
        path,
        OFlags::TRUNC,
        Mode::from_raw_mode(0o666),
    )?;
    #[cfg(not(unix))]
    let mut file = {
        check_autosync_path(create_parent(path)?)?;
        check_autosync_path(path)?;
        fs::File::create(path)?
    };
    file.write_all(contents.as_bytes())
}

/// Create the autosync log directory and log file with owner-only permissions
/// (0700 directory, 0600 file). The log can record local file paths, so it must
/// not be readable by other users on the machine. Existing, looser permissions
/// are tightened on every install.
pub(crate) fn ensure_private_log(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let parent = open_parent(path)?;
        parent.set_permissions(fs::Permissions::from_mode(0o700))?;
        let log = open_autosync_file(&parent, path, OFlags::APPEND, Mode::from_raw_mode(0o600))?;
        log.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    {
        check_autosync_path(create_parent(path)?)?;
        check_autosync_path(path)?;
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
    }
    Ok(())
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn plist_contents(
    binary: &Path,
    home: &Path,
    label: &str,
    log_path: &Path,
    interval: u64,
) -> Result<String, String> {
    fn path_xml(path: &Path) -> Result<String, String> {
        let value = path.to_str().ok_or("autosync paths must be valid UTF-8")?;
        if value.chars().any(char::is_control) {
            return Err("autosync paths must not contain control characters".to_owned());
        }
        Ok(xml_escape(value))
    }
    let binary = path_xml(binary)?;
    let log = path_xml(log_path)?;
    let home = path_xml(home)?;
    Ok(format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
<plist version=\"1.0\">\n\
<dict>\n\
  <key>Label</key><string>{label}</string>\n\
  <key>ProgramArguments</key>\n\
  <array>\n\
    <string>{binary}</string>\n\
    <string>--json</string>\n\
    <string>autosync</string>\n\
    <string>tick</string>\n\
  </array>\n\
  <key>EnvironmentVariables</key>\n\
  <dict><key>NOESORA_HOME</key><string>{home}</string></dict>\n\
  <key>RunAtLoad</key><true/>\n\
  <key>StartInterval</key><integer>{interval}</integer>\n\
  <key>StandardOutPath</key><string>{log}</string>\n\
  <key>StandardErrorPath</key><string>{log}</string>\n\
</dict>\n\
</plist>\n"
    ))
}

fn verified_interval(
    text: &str,
    binary: &Path,
    home: &Path,
    label: &str,
    log: &Path,
) -> Option<u64> {
    let key = text.find("<key>StartInterval</key>")?;
    let rest = &text[key..];
    let open = rest.find("<integer>")? + "<integer>".len();
    let close = rest[open..].find("</integer>")?;
    let interval = rest[open..open + close].parse().ok()?;
    if !(MIN_INTERVAL_SECONDS..=MAX_INTERVAL_SECONDS).contains(&interval) {
        return None;
    }
    (text == plist_contents(binary, home, label, log, interval).ok()?).then_some(interval)
}

fn last_log_line(path: &Path) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    text.lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .map(|line| line.chars().take(300).collect())
}

/// One-line status for `noesora status` output.
pub(crate) fn status_hint() -> &'static str {
    "Run `noesora autosync status` to check background autosync for this store."
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plist_runs_one_local_tick_on_interval() {
        let contents = plist_contents(
            Path::new("/Users/test/.local/bin/noesora"),
            Path::new("/Users/test/isolated & memory"),
            "xyz.noesora.autosync.test",
            Path::new("/Users/test/.noesora/logs/local-autosync.log"),
            60,
        )
        .unwrap();
        assert!(contents.contains("<string>xyz.noesora.autosync.test</string>"));
        assert!(contents
            .contains("<key>NOESORA_HOME</key><string>/Users/test/isolated &amp; memory</string>"));
        assert!(contents.contains("<string>/Users/test/.local/bin/noesora</string>"));
        assert!(contents.contains("<string>--json</string>"));
        assert!(contents.contains("<string>autosync</string>"));
        assert!(contents.contains("<string>tick</string>"));
        assert!(contents.contains("<key>StartInterval</key><integer>60</integer>"));
        assert!(contents.contains("<key>RunAtLoad</key><true/>"));
        assert!(contents.contains("local-autosync.log"));
        // The local tick must not embed a cloud command; cloud uploads stay
        // in the separately paced `cloud autosync` job.
        assert!(!contents.contains("<string>cloud</string>"));
    }

    #[test]
    fn interval_round_trips_through_the_plist() {
        let dir = std::env::temp_dir().join(format!(
            "noesora-plist-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("job.plist");
        let binary = Path::new("/bin/true");
        let label = "xyz.noesora.autosync.test";
        let log = dir.join("log");
        for interval in [120, 60] {
            write_plist(
                &path,
                &plist_contents(binary, &dir, label, &log, interval).unwrap(),
            )
            .unwrap();
            let text = fs::read_to_string(&path).unwrap();
            assert_eq!(
                verified_interval(&text, binary, &dir, label, &log),
                Some(interval)
            );
            for (before, after) in [
                ("NOESORA_HOME", "HOME"),
                ("<string>tick</string>", "<string>enable</string>"),
                ("StandardOutPath", "AnotherPath"),
                (label, "xyz.noesora.autosync.other"),
            ] {
                assert_eq!(
                    verified_interval(&text.replace(before, after), binary, &dir, label, &log),
                    None
                );
            }
        }
        let fresh = dir.join("LaunchAgents").join("job.plist");
        write_plist(&fresh, "plist contents").unwrap();
        assert_eq!(fs::read_to_string(fresh).unwrap(), "plist contents");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn autosync_writes_refuse_symlinks() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let temp = crate::cloud::test_support::TempStore::new();
        let paths = temp.path.join("autosync");
        fs::create_dir(&paths).unwrap();
        let target = temp.path.join("target");
        fs::write(&target, "unchanged").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
        let missing = temp.path.join("missing-target");

        for target in [&target, &missing] {
            let plist = paths.join("job.plist");
            let log = paths.join("autosync.log");
            symlink(target, &plist).unwrap();
            symlink(target, &log).unwrap();
            assert!(write_plist(&plist, "new plist").is_err());
            assert!(ensure_private_log(&log).is_err());
            assert_eq!(fs::read_link(&plist).unwrap(), *target);
            assert_eq!(fs::read_link(&log).unwrap(), *target);
            fs::remove_file(plist).unwrap();
            fs::remove_file(log).unwrap();
        }

        assert_eq!(fs::read_to_string(&target).unwrap(), "unchanged");
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o644
        );
        assert!(!missing.exists());

        let linked_dir = temp.path.join("linked-dir");
        symlink(&paths, &linked_dir).unwrap();
        assert!(write_plist(&linked_dir.join("job.plist"), "new plist").is_err());
        assert!(ensure_private_log(&linked_dir.join("autosync.log")).is_err());
        assert!(fs::read_dir(paths).unwrap().next().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn log_directory_and_file_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        fn mode_of(path: &Path) -> u32 {
            fs::metadata(path).unwrap().permissions().mode() & 0o777
        }

        let dir = std::env::temp_dir().join(format!(
            "noesora-autosync-log-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let log_dir = dir.join("logs");
        let log_path = log_dir.join("local-autosync.log");

        // Pre-create both with loose permissions to prove they get tightened.
        fs::create_dir_all(&log_dir).unwrap();
        fs::set_permissions(&log_dir, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(&log_path, "existing line\n").unwrap();
        fs::set_permissions(&log_path, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(mode_of(&log_dir), 0o755);
        assert_eq!(mode_of(&log_path), 0o644);

        ensure_private_log(&log_path).unwrap();
        assert_eq!(mode_of(&log_dir), 0o700);
        assert_eq!(mode_of(&log_path), 0o600);
        // Tightening must not truncate existing log contents.
        assert_eq!(fs::read_to_string(&log_path).unwrap(), "existing line\n");

        // A fresh path creates both entries with the same private modes.
        let fresh_dir = dir.join("fresh-logs");
        let fresh_log = fresh_dir.join("local-autosync.log");
        ensure_private_log(&fresh_log).unwrap();
        assert_eq!(mode_of(&fresh_dir), 0o700);
        assert_eq!(mode_of(&fresh_log), 0o600);
        assert!(fresh_log.exists());

        fs::remove_dir_all(&dir).unwrap();
    }
}
