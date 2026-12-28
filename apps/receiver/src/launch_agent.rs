//! LaunchAgent (Login Item) plist management.
//!
//! The login item is a user-space LaunchAgent plist at
//! `~/Library/LaunchAgents/local.syahril.bt-audio-receiver.plist` pointing at
//! the packaged `.app` executable. No `sudo`, no system directories.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

pub const LAUNCH_AGENT_LABEL: &str = "local.syahril.bt-audio-receiver";
pub const APP_BUNDLE_NAME: &str = "BT Audio Receiver SYH.app";
pub const APP_EXECUTABLE_NAME: &str = "syahril-mac-receiver";

fn home_dir() -> Result<PathBuf, String> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| "HOME environment variable is not set".to_owned())
}

pub fn default_plist_path() -> Result<PathBuf, String> {
    Ok(home_dir()?
        .join("Library/LaunchAgents")
        .join(format!("{LAUNCH_AGENT_LABEL}.plist")))
}

pub fn default_app_executable_path() -> Result<PathBuf, String> {
    // /Applications, not ~/Applications: Spotlight / the macOS 26 Apps
    // launcher largely ignore the home folder, so the bundle lives where
    // the launcher looks. Writable without sudo for admin users.
    Ok(PathBuf::from("/Applications")
        .join(APP_BUNDLE_NAME)
        .join("Contents/MacOS")
        .join(APP_EXECUTABLE_NAME))
}

pub fn default_log_path() -> Result<PathBuf, String> {
    Ok(home_dir()?
        .join("Library/Logs")
        .join(format!("{LAUNCH_AGENT_LABEL}.log")))
}

fn xml_escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

pub fn render_launch_agent_plist(executable: &Path, log_path: &Path) -> String {
    let exe = xml_escape(&executable.to_string_lossy());
    let log = xml_escape(&log_path.to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LAUNCH_AGENT_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <false/>
    <key>StandardOutPath</key>
    <string>{log}</string>
    <key>StandardErrorPath</key>
    <string>{log}</string>
</dict>
</plist>
"#
    )
}

#[derive(Debug, Clone)]
pub struct LaunchAgentManager {
    plist_path: PathBuf,
}

impl LaunchAgentManager {
    pub fn new(plist_path: PathBuf) -> Self {
        Self { plist_path }
    }

    pub fn is_installed(&self) -> bool {
        self.plist_path.is_file()
    }

    /// Write the plist atomically (temp file in the same directory + rename).
    pub fn install(&self, executable: &Path, log_path: &Path) -> Result<(), String> {
        let dir = self
            .plist_path
            .parent()
            .ok_or_else(|| format!("invalid plist path {}", self.plist_path.display()))?;
        fs::create_dir_all(dir)
            .map_err(|err| format!("failed to create {}: {err}", dir.display()))?;
        let rendered = render_launch_agent_plist(executable, log_path);
        let tmp_path = dir.join(format!(
            ".{LAUNCH_AGENT_LABEL}.plist.tmp-{}",
            std::process::id()
        ));
        {
            let mut file = fs::File::create(&tmp_path)
                .map_err(|err| format!("failed to create {}: {err}", tmp_path.display()))?;
            file.write_all(rendered.as_bytes())
                .map_err(|err| format!("failed to write {}: {err}", tmp_path.display()))?;
            file.sync_all()
                .map_err(|err| format!("failed to sync {}: {err}", tmp_path.display()))?;
        }
        fs::rename(&tmp_path, &self.plist_path).map_err(|err| {
            let _ = fs::remove_file(&tmp_path);
            format!("failed to install {}: {err}", self.plist_path.display())
        })?;
        Ok(())
    }

    /// Remove the plist. A missing file is success (already uninstalled).
    pub fn uninstall(&self) -> Result<(), String> {
        match fs::remove_file(&self.plist_path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(format!(
                "failed to remove {}: {err}",
                self.plist_path.display()
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    #[test]
    fn launch_agent_plist_is_valid_xml_handles_spaces_and_installs_uninstalls_atomically() {
        let dir = std::env::temp_dir().join(format!(
            "bt-receiver-launch-agent-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let plist_path = dir.join("local.syahril.bt-audio-receiver.plist");
        let manager = LaunchAgentManager::new(plist_path.clone());

        let exe = Path::new(
            "/Users/Test User/Applications/BT Audio Receiver SYH.app/Contents/MacOS/syahril-mac-receiver",
        );
        let log = Path::new("/Users/Test User/Library/Logs/a&b.log");
        let rendered = render_launch_agent_plist(exe, log);
        assert!(rendered.contains("<string>local.syahril.bt-audio-receiver</string>"));
        assert!(rendered.contains("BT Audio Receiver SYH.app/Contents/MacOS/syahril-mac-receiver"));
        assert!(rendered.contains("a&amp;b.log"));
        assert!(rendered.contains("<key>RunAtLoad</key>"));
        assert!(rendered.contains("<key>KeepAlive</key>"));

        assert!(!manager.is_installed());
        manager.install(exe, log).unwrap();
        assert!(manager.is_installed());
        let on_disk = std::fs::read_to_string(&plist_path).unwrap();
        assert_eq!(on_disk, rendered);

        // plutil is macOS-only; this workspace only builds/tests on macOS.
        let lint = Command::new("plutil")
            .arg("-lint")
            .arg(&plist_path)
            .output()
            .expect("plutil must exist on macOS");
        assert!(
            lint.status.success(),
            "plutil -lint failed: {}",
            String::from_utf8_lossy(&lint.stderr)
        );

        manager.uninstall().unwrap();
        assert!(!manager.is_installed());
        // Second uninstall is a no-op success.
        manager.uninstall().unwrap();

        let _ = std::fs::remove_dir_all(&dir);
        let _: PathBuf = plist_path;
    }
}
