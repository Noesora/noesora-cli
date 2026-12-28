//! Background autosync for the personal Cloud using a macOS LaunchAgent.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as ProcessCommand;

use chrono::{DateTime, SecondsFormat, Utc};
use noesora_engine::Store;
use serde_json::{json, Value};

use super::{CloudError, CloudOutput};

pub(crate) const AUTOSYNC_LABEL: &str = "xyz.noesora.cloud-autosync";
pub(crate) const AUTOSYNC_INTERVAL_SECONDS: u64 = 60;

pub(crate) fn enable(store: &Store) -> Result<CloudOutput, CloudError> {
    let plist = plist_path()?;
    let log_path = log_path(store)?;
    ensure_parent(&plist)?;
    ensure_private_log(&log_path)?;
    let binary = std::env::current_exe().map_err(|_| {
        CloudError::new(
            "CLOUD_AUTOSYNC_FAILED",
            "Could not resolve the current noesora binary path. Reinstall the CLI and retry `noesora cloud autosync enable`.",
        )
    })?;
    let contents = plist_contents(&binary, &log_path, AUTOSYNC_INTERVAL_SECONDS);
    fs::write(&plist, contents).map_err(|_| {
        CloudError::new(
            "CLOUD_AUTOSYNC_FAILED",
            "Could not write the autosync LaunchAgent plist. Check permissions for ~/Library/LaunchAgents and retry.",
        )
    })?;
    let _ = ProcessCommand::new("launchctl")
        .args(["unload", "-w"])
        .arg(&plist)
        .status();
    let output = ProcessCommand::new("launchctl")
        .args(["load", "-w"])
        .arg(&plist)
        .output()
        .map_err(|_| {
            CloudError::new(
                "CLOUD_AUTOSYNC_FAILED",
                "Could not run launchctl to load the autosync job. This command is supported on macOS only.",
            )
        })?;
    if !output.status.success() {
        return Err(CloudError::new(
            "CLOUD_AUTOSYNC_FAILED",
            "launchctl could not load the autosync job. Run `noesora cloud autosync status` and retry.",
        ));
    }
    Ok(CloudOutput::success(
        "cloud autosync enable",
        json!({
            "enabled": true,
            "label": AUTOSYNC_LABEL,
            "plist_path": plist,
            "interval_seconds": AUTOSYNC_INTERVAL_SECONDS,
            "log_path": log_path,
            "binary": binary,
        }),
        format!(
            "Cloud autosync enabled. The job runs `noesora --json cloud sync` every {AUTOSYNC_INTERVAL_SECONDS} seconds and at login. Logs: {}",
            log_path.display()
        ),
    ))
}

pub(crate) fn disable(store: &Store) -> Result<CloudOutput, CloudError> {
    let plist = plist_path()?;
    let log_path = log_path(store)?;
    let existed = plist.exists();
    if existed {
        let _ = ProcessCommand::new("launchctl")
            .args(["unload", "-w"])
            .arg(&plist)
            .status();
        fs::remove_file(&plist).map_err(|_| {
            CloudError::new(
                "CLOUD_AUTOSYNC_FAILED",
                "Could not remove the autosync LaunchAgent plist. Check permissions and retry.",
            )
        })?;
    }
    Ok(CloudOutput::success(
        "cloud autosync disable",
        json!({
            "enabled": false,
            "label": AUTOSYNC_LABEL,
            "plist_path": plist,
            "removed": existed,
            "log_path": log_path,
        }),
        if existed {
            "Cloud autosync disabled.".to_owned()
        } else {
            "Cloud autosync was not enabled.".to_owned()
        },
    ))
}

pub(crate) fn status(store: &Store) -> Result<CloudOutput, CloudError> {
    let plist = plist_path()?;
    let log_path = log_path(store)?;
    status_for(&plist, &log_path)
}

fn status_for(plist: &Path, log_path: &Path) -> Result<CloudOutput, CloudError> {
    let enabled = plist.exists();
    let loaded = enabled
        && ProcessCommand::new("launchctl")
            .args(["list", AUTOSYNC_LABEL])
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false);
    let last_log_line = last_log_line(log_path);
    let log_modified_at = log_modified_at(log_path);
    let last_result = last_json_result(log_path);
    let last_error = last_error(last_result.as_ref());
    let text = format!(
        "Cloud autosync: {}. Label: {}. Plist: {}. Log: {}.",
        if loaded {
            "loaded"
        } else if enabled {
            "enabled but not loaded"
        } else {
            "not enabled"
        },
        AUTOSYNC_LABEL,
        plist.display(),
        log_path.display()
    );
    Ok(CloudOutput::success(
        "cloud autosync status",
        json!({
            "enabled": enabled,
            "loaded": loaded,
            "label": AUTOSYNC_LABEL,
            "plist_path": plist,
            "interval_seconds": AUTOSYNC_INTERVAL_SECONDS,
            "log_path": log_path,
            "last_log_line": last_log_line,
            "log_modified_at": log_modified_at,
            "last_result": last_result,
            "last_error": last_error,
        }),
        text,
    ))
}

fn home_dir() -> Result<PathBuf, CloudError> {
    std::env::var("HOME").map(PathBuf::from).map_err(|_| {
        CloudError::new(
            "CLOUD_AUTOSYNC_FAILED",
            "HOME is not set, so the autosync LaunchAgent path is unknown. Set HOME and retry.",
        )
    })
}

fn plist_path() -> Result<PathBuf, CloudError> {
    Ok(home_dir()?
        .join("Library")
        .join("LaunchAgents")
        .join(format!("{AUTOSYNC_LABEL}.plist")))
}

fn log_path(store: &Store) -> Result<PathBuf, CloudError> {
    let root = store.root();
    let base = root.parent().unwrap_or(root);
    Ok(base.join("logs").join("autosync.log"))
}

fn ensure_parent(path: &Path) -> Result<(), CloudError> {
    let Some(parent) = path.parent() else {
        return Err(CloudError::new(
            "CLOUD_AUTOSYNC_FAILED",
            "The autosync path has no parent directory. Check HOME and retry.",
        ));
    };
    fs::create_dir_all(parent).map_err(|_| {
        CloudError::new(
            "CLOUD_AUTOSYNC_FAILED",
            "Could not create the autosync directory. Check permissions and retry.",
        )
    })
}

#[cfg(unix)]
fn ensure_private_log(path: &Path) -> Result<(), CloudError> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let Some(parent) = path.parent() else {
        return Err(CloudError::new(
            "CLOUD_AUTOSYNC_FAILED",
            "The autosync log path has no parent directory. Check HOME and retry.",
        ));
    };
    fs::create_dir_all(parent).map_err(|_| {
        CloudError::new(
            "CLOUD_AUTOSYNC_FAILED",
            "Could not create the autosync log directory. Check permissions and retry.",
        )
    })?;
    fs::set_permissions(parent, fs::Permissions::from_mode(0o700)).map_err(|_| {
        CloudError::new(
            "CLOUD_AUTOSYNC_FAILED",
            "Could not restrict the autosync log directory to 0700. Check permissions and retry.",
        )
    })?;
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)
        .map_err(|_| {
            CloudError::new(
                "CLOUD_AUTOSYNC_FAILED",
                "Could not create the autosync log file. Check permissions and retry.",
            )
        })?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|_| {
        CloudError::new(
            "CLOUD_AUTOSYNC_FAILED",
            "Could not restrict the autosync log file to 0600. Check permissions and retry.",
        )
    })
}

#[cfg(not(unix))]
fn ensure_private_log(path: &Path) -> Result<(), CloudError> {
    ensure_parent(path)?;
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map(|_| ())
        .map_err(|_| {
            CloudError::new(
                "CLOUD_AUTOSYNC_FAILED",
                "Could not create the autosync log file. Check permissions and retry.",
            )
        })
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

pub(crate) fn plist_contents(binary: &Path, log_path: &Path, interval: u64) -> String {
    let binary = xml_escape(&binary.display().to_string());
    let log = xml_escape(&log_path.display().to_string());
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
<plist version=\"1.0\">\n\
<dict>\n\
  <key>Label</key><string>{AUTOSYNC_LABEL}</string>\n\
  <key>ProgramArguments</key>\n\
  <array>\n\
    <string>{binary}</string>\n\
    <string>--json</string>\n\
    <string>cloud</string>\n\
    <string>sync</string>\n\
  </array>\n\
  <key>RunAtLoad</key><true/>\n\
  <key>StartInterval</key><integer>{interval}</integer>\n\
  <key>StandardOutPath</key><string>{log}</string>\n\
  <key>StandardErrorPath</key><string>{log}</string>\n\
</dict>\n\
</plist>\n"
    )
}

fn last_log_line(path: &Path) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    text.lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .map(|line| line.chars().take(300).collect())
}

fn log_modified_at(path: &Path) -> Option<String> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    Some(DateTime::<Utc>::from(modified).to_rfc3339_opts(SecondsFormat::Millis, true))
}

fn last_json_result(path: &Path) -> Option<Value> {
    let text = fs::read_to_string(path).ok()?;
    text.lines().rev().find_map(|line| {
        let value: Value = serde_json::from_str(line.trim()).ok()?;
        value.is_object().then_some(value)
    })
}

fn last_error(result: Option<&Value>) -> Option<Value> {
    let result = result?;
    if result.get("ok") != Some(&Value::Bool(false)) {
        return None;
    }
    Some(json!({
        "code": result.get("code").cloned().unwrap_or(Value::Null),
        "error": result.get("error").cloned().unwrap_or(Value::Null),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plist_contains_exact_sync_command_and_interval() {
        let contents = plist_contents(
            Path::new("/Users/test/.local/bin/noesora"),
            Path::new("/Users/test/.noesora/logs/autosync.log"),
            60,
        );
        assert!(contents.contains("<string>xyz.noesora.cloud-autosync</string>"));
        assert!(contents.contains("<string>/Users/test/.local/bin/noesora</string>"));
        assert!(contents.contains("<string>--json</string>"));
        assert!(contents.contains("<string>cloud</string>"));
        assert!(contents.contains("<string>sync</string>"));
        assert!(contents.contains("<key>StartInterval</key><integer>60</integer>"));
        assert!(contents.contains("<key>RunAtLoad</key><true/>"));
        assert!(contents.contains("StandardErrorPath"));
        assert!(contents.contains("autosync.log"));
    }

    #[test]
    fn plist_escapes_xml_special_characters() {
        let contents = plist_contents(
            Path::new("/tmp/a&b/noesora"),
            Path::new("/tmp/log&x/autosync.log"),
            60,
        );
        assert!(contents.contains("/tmp/a&amp;b/noesora"));
        assert!(contents.contains("/tmp/log&amp;x/autosync.log"));
    }

    #[test]
    fn status_reports_log_mtime_last_result_and_last_error() {
        let temp = crate::cloud::test_support::TempStore::new();
        let plist = temp.path.join("missing.plist");
        let log = temp.path.join("autosync.log");
        fs::write(
            &log,
            concat!(
                "cloud sync: syncing records... 0/1\n",
                "{\"ok\":true,\"command\":\"cloud sync\",\"created\":1,\"failed\":0}\n",
                "cloud sync: syncing records... 1/1\n",
                "{\"ok\":false,\"command\":\"cloud sync\",\"created\":0,\"failed\":2,\"code\":\"CLOUD_SYNC_INCOMPLETE\",\"error\":\"2 record(s) failed.\"}\n",
                "cloud sync: partial line"
            ),
        )
        .expect("write autosync log");

        let output = status_for(&plist, &log).expect("autosync status");
        assert_eq!(output.payload["ok"], true);
        assert_eq!(output.payload["command"], "cloud autosync status");
        assert_eq!(output.payload["enabled"], false);
        assert_eq!(output.payload["loaded"], false);
        assert_eq!(output.payload["log_path"], json!(log));
        let modified = output.payload["log_modified_at"]
            .as_str()
            .expect("RFC3339 log mtime");
        chrono::DateTime::parse_from_rfc3339(modified).expect("RFC3339 log modified_at");
        assert_eq!(
            output.payload["last_result"],
            json!({
                "ok": false,
                "command": "cloud sync",
                "created": 0,
                "failed": 2,
                "code": "CLOUD_SYNC_INCOMPLETE",
                "error": "2 record(s) failed.",
            })
        );
        assert_eq!(
            output.payload["last_error"],
            json!({"code": "CLOUD_SYNC_INCOMPLETE", "error": "2 record(s) failed."})
        );
        assert_eq!(output.payload["last_log_line"], "cloud sync: partial line");

        fs::write(
            &log,
            "cloud sync: progress\n{\"ok\":true,\"created\":0,\"failed\":0}\n",
        )
        .expect("write successful log");
        let success = status_for(&plist, &log).expect("successful autosync status");
        assert_eq!(success.payload["last_result"]["ok"], true);
        assert_eq!(success.payload["last_error"], Value::Null);

        // Missing or unreadable/partial logs must not crash status.
        let missing = status_for(&plist, &temp.path.join("absent.log")).expect("missing log");
        assert_eq!(missing.payload["log_modified_at"], Value::Null);
        assert_eq!(missing.payload["last_result"], Value::Null);
        assert_eq!(missing.payload["last_error"], Value::Null);
        assert_eq!(missing.payload["last_log_line"], Value::Null);

        let partial = temp.path.join("partial.log");
        fs::write(&partial, "not json\n{\"ok\":false,").expect("write partial log");
        let partial = status_for(&plist, &partial).expect("partial log status");
        assert!(partial.payload["log_modified_at"].is_string());
        assert_eq!(partial.payload["last_result"], Value::Null);
        assert_eq!(partial.payload["last_error"], Value::Null);
    }

    #[cfg(unix)]
    #[test]
    fn ensure_private_log_creates_0700_dir_and_0600_file() {
        use std::os::unix::fs::PermissionsExt;

        let temp = crate::cloud::test_support::TempStore::new();
        let logs = temp.path.join("logs");
        let log = logs.join("autosync.log");
        ensure_private_log(&log).expect("create private autosync log");

        let dir_mode = fs::metadata(&logs)
            .expect("log directory metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        let file_mode = fs::metadata(&log)
            .expect("log file metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(file_mode, 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn ensure_private_log_tightens_existing_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let temp = crate::cloud::test_support::TempStore::new();
        let logs = temp.path.join("logs");
        let log = logs.join("autosync.log");
        fs::create_dir_all(&logs).expect("create loose log directory");
        fs::write(&log, "existing log\n").expect("write loose log file");
        fs::set_permissions(&logs, fs::Permissions::from_mode(0o755))
            .expect("loosen log directory");
        fs::set_permissions(&log, fs::Permissions::from_mode(0o644)).expect("loosen log file");

        ensure_private_log(&log).expect("tighten autosync log permissions");

        let dir_mode = fs::metadata(&logs)
            .expect("log directory metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        let file_mode = fs::metadata(&log)
            .expect("log file metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(file_mode, 0o600);
        assert_eq!(
            fs::read_to_string(&log).expect("read log file"),
            "existing log\n"
        );
    }
}
