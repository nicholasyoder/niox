//! The LaunchAgent that starts niox-mac at login.
//!
//! `KeepAlive` restarts it if it fails or crashes (launchd throttles
//! restarts to one every 10 seconds), but not after Quit from its menu
//! bar item, a clean exit, which lasts until the next login; and `ProcessType=Interactive` keeps
//! it out of App Nap and background throttling, since it's on the input
//! path. Its stderr, which is all it logs to, goes to a file in
//! `~/Library/Logs`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::Context as _;

/// The agent's launchd label, also its plist's name.
pub const LABEL: &str = "io.github.nicholasyoder.niox";

#[derive(Debug)]
pub struct Agent {
    plist: PathBuf,
    log: PathBuf,
}

impl Agent {
    pub fn new(home: &Path) -> Self {
        Self {
            plist: home.join(format!("Library/LaunchAgents/{LABEL}.plist")),
            log: home.join("Library/Logs/niox-mac.log"),
        }
    }

    pub fn plist(&self) -> &Path {
        &self.plist
    }

    pub fn log(&self) -> &Path {
        &self.log
    }

    /// Writes the agent's plist for `exe` reading `config`, replacing any
    /// already loaded, and starts it.
    pub fn install(&self, exe: &Path, config: &Path) -> anyhow::Result<()> {
        if let Some(dir) = self.plist.parent() {
            fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        if let Some(dir) = self.log.parent() {
            fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        // Unloading one that isn't loaded fails; that's fine.
        let _ = launchctl(&["bootout", &service()?]);
        fs::write(&self.plist, plist(exe, config, &self.log))
            .with_context(|| format!("writing {}", self.plist.display()))?;
        launchctl(&["bootstrap", &domain()?, &self.plist.to_string_lossy()])
    }

    /// Stops the agent and removes its plist.
    pub fn uninstall(&self) -> anyhow::Result<()> {
        let _ = launchctl(&["bootout", &service()?]);
        match fs::remove_file(&self.plist) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e).with_context(|| format!("removing {}", self.plist.display())),
        }
    }

    /// Restarts the running agent.
    pub fn restart(&self) -> anyhow::Result<()> {
        launchctl(&["kickstart", "-k", &service()?])
    }
}

/// The agent's plist.
fn plist(exe: &Path, config: &Path, log: &Path) -> String {
    let [exe, config, log] = [exe, config, log].map(|p| escape(&p.to_string_lossy()));
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
        <string>--config</string>
        <string>{config}</string>
        <string>run</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>ProcessType</key>
    <string>Interactive</string>
    <key>StandardErrorPath</key>
    <string>{log}</string>
</dict>
</plist>
"#
    )
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// This user's GUI domain, `gui/<uid>`.
fn domain() -> anyhow::Result<String> {
    let out = Command::new("id")
        .arg("-u")
        .output()
        .context("running id -u")?;
    let uid = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    anyhow::ensure!(out.status.success() && !uid.is_empty(), "id -u failed");
    Ok(format!("gui/{uid}"))
}

/// The agent's service target, `gui/<uid>/<label>`.
fn service() -> anyhow::Result<String> {
    Ok(format!("{}/{LABEL}", domain()?))
}

fn launchctl(args: &[&str]) -> anyhow::Result<()> {
    let out = Command::new("launchctl")
        .args(args)
        .output()
        .context("running launchctl")?;
    anyhow::ensure!(
        out.status.success(),
        "launchctl {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plist_runs_this_binary_with_its_config_and_escapes_paths() {
        let text = plist(
            Path::new("/Applications/a&b.app/niox-mac"),
            Path::new("/Users/me/Library/Application Support/niox/niox.toml"),
            Path::new("/Users/me/Library/Logs/niox-mac.log"),
        );
        assert!(text.contains("<string>/Applications/a&amp;b.app/niox-mac</string>"));
        assert!(text.contains(
            "<string>/Users/me/Library/Application Support/niox/niox.toml</string>\n        <string>run</string>"
        ));
        assert!(text.contains(
            "<key>KeepAlive</key>\n    <dict>\n        <key>SuccessfulExit</key>\n        <false/>"
        ));
        assert!(text.contains("<string>Interactive</string>"));
        assert!(!text.contains("a&b"));
    }

    #[test]
    fn paths_are_under_home() {
        let agent = Agent::new(Path::new("/Users/me"));
        assert_eq!(
            agent.plist(),
            Path::new("/Users/me/Library/LaunchAgents/io.github.nicholasyoder.niox.plist")
        );
        assert_eq!(
            agent.log(),
            Path::new("/Users/me/Library/Logs/niox-mac.log")
        );
    }
}
