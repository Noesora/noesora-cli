//! Background autosync for the personal Cloud using a macOS LaunchAgent.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as ProcessCommand;

use noesora_engine::Store;
use serde_json::json;

use super::{CloudError, CloudOutput};

pub(crate) const AUTOSYNC_LABEL: &str = "xyz.noesora.cloud-autosync";
pub(crate) const AUTOSYNC_INTERVAL_SECONDS: u64 = 60;

pub(crate) fn enable(store: &Store) -> Result<CloudOutput, CloudError> {
    let plist = plist_path()?;
    let log_path = log_path(store)?;
    ensure_parent(&plist)?;
    ensure_parent(&log_path)?;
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
    let enabled = plist.exists();
    let loaded = enabled
        && ProcessCommand::new("launchctl")
            .args(["list", AUTOSYNC_LABEL])
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false);
    let last_log_line = last_log_line(&log_path);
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
}
