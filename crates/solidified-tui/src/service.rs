//! `daemon install|uninstall`: run the daemon at login as a systemd user unit
//! (Linux/BSD) or a launchd agent (macOS). Windows has no IPC yet, so no task.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

const NAME: &str = "solidified-tui";
#[cfg(target_os = "macos")]
const LABEL: &str = "org.solidified-tui.daemon";

/// The service file for this binary and data dir. A custom data dir
/// (`SOLIDIFIED_TUI_DATA_DIR`) is passed on so the service uses the same one.
fn unit(exe: &Path, data_dir: Option<&Path>) -> String {
    let env = data_dir
        .map(|d| format!("Environment=\"SOLIDIFIED_TUI_DATA_DIR={}\"\n", d.display()))
        .unwrap_or_default();
    format!(
        "[Unit]\nDescription=solidified-tui sync daemon\n\
         After=network-online.target\n\n\
         [Service]\nExecStart=\"{}\" daemon\n{env}Restart=on-failure\nRestartSec=30\n\n\
         [Install]\nWantedBy=default.target\n",
        exe.display()
    )
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn plist(exe: &Path, data_dir: Option<&Path>, path_var: &str, log: &Path) -> String {
    fn esc(s: &str) -> String {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    }
    let dd = data_dir
        .map(|d| {
            format!(
                "    <key>SOLIDIFIED_TUI_DATA_DIR</key><string>{}</string>\n",
                esc(&d.display().to_string())
            )
        })
        .unwrap_or_default();
    // launchd's PATH is /usr/bin:/bin:/usr/sbin:/sbin; keep the installer's so
    // the daemon finds mpv from Homebrew.
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>org.solidified-tui.daemon</string>
  <key>ProgramArguments</key>
  <array><string>{}</string><string>daemon</string></array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>PATH</key><string>{}</string>
{dd}  </dict>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>
  <key>ThrottleInterval</key><integer>30</integer>
  <key>StandardErrorPath</key><string>{}</string>
</dict>
</plist>
"#,
        esc(&exe.display().to_string()),
        esc(path_var),
        esc(&log.display().to_string())
    )
}

fn run(cmd: &mut Command) -> Result<()> {
    let st = cmd
        .status()
        .with_context(|| format!("cannot run {cmd:?}"))?;
    if !st.success() {
        bail!("{cmd:?} failed ({st})");
    }
    Ok(())
}

fn custom_data_dir() -> Option<PathBuf> {
    std::env::var_os("SOLIDIFIED_TUI_DATA_DIR").map(|d| std::path::absolute(d).unwrap_or_default())
}

fn file() -> Result<PathBuf> {
    let base = directories::BaseDirs::new().context("no home directory")?;
    Ok(if cfg!(target_os = "macos") {
        base.home_dir()
            .join("Library/LaunchAgents")
            .join("org.solidified-tui.daemon.plist")
    } else {
        base.config_dir()
            .join("systemd/user")
            .join(format!("{NAME}.service"))
    })
}

/// The service file, if `daemon install` wrote one.
pub fn installed() -> Option<PathBuf> {
    file().ok().filter(|p| p.exists())
}

pub fn install(data_dir: &Path) -> Result<()> {
    if cfg!(windows) {
        bail!("not supported on Windows yet; run `solidified-tui daemon` instead");
    }
    stop();
    // A daemon started by hand would hold the lock and make the service exit.
    if crate::daemon::try_lock(data_dir)?.is_none() {
        bail!("a daemon is already running for this data dir; stop it first");
    }
    let exe = std::env::current_exe()?.canonicalize()?;
    let path = file()?;
    std::fs::create_dir_all(path.parent().unwrap())?;
    let dd = custom_data_dir();
    #[cfg(target_os = "macos")]
    {
        let uid = uid()?;
        let path_var = std::env::var("PATH").unwrap_or_default();
        std::fs::write(
            &path,
            plist(&exe, dd.as_deref(), &path_var, &data_dir.join("daemon.err")),
        )?;
        run(Command::new("launchctl")
            .args(["bootstrap", &format!("gui/{uid}")])
            .arg(&path))?;
    }
    #[cfg(not(target_os = "macos"))]
    {
        std::fs::write(&path, unit(&exe, dd.as_deref()))?;
        run(Command::new("systemctl").args(["--user", "daemon-reload"]))?;
        run(Command::new("systemctl").args(["--user", "enable", "--now", NAME]))?;
    }
    println!(
        "installed {} (log: {})",
        path.display(),
        data_dir.join("daemon.log").display()
    );
    Ok(())
}

pub fn uninstall() -> Result<()> {
    let path = file()?;
    if !path.exists() {
        println!("not installed ({} missing)", path.display());
        return Ok(());
    }
    stop();
    #[cfg(not(target_os = "macos"))]
    let _ = Command::new("systemctl")
        .args(["--user", "disable", NAME])
        .status();
    std::fs::remove_file(&path)?;
    #[cfg(not(target_os = "macos"))]
    let _ = Command::new("systemctl")
        .args(["--user", "daemon-reload"])
        .status();
    println!("removed {}", path.display());
    Ok(())
}

/// Stops an installed service (if any); errors mean there was none.
fn stop() {
    #[cfg(target_os = "macos")]
    if let Ok(uid) = uid() {
        let _ = Command::new("launchctl")
            .args(["bootout", &format!("gui/{uid}/{LABEL}")])
            .status();
    }
    #[cfg(not(target_os = "macos"))]
    let _ = Command::new("systemctl")
        .args(["--user", "stop", NAME])
        .stderr(std::process::Stdio::null())
        .status();
}

/// The user id for launchctl's `gui/<uid>` domain (`unsafe_code` is denied, so `id -u`).
#[cfg(target_os = "macos")]
fn uid() -> Result<String> {
    let out = Command::new("id").arg("-u").output()?;
    Ok(String::from_utf8(out.stdout)?.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_passes_custom_data_dir() {
        let u = unit(Path::new("/opt/x y/solidified-tui"), Some(Path::new("/d")));
        assert!(u.contains("ExecStart=\"/opt/x y/solidified-tui\" daemon\n"));
        assert!(u.contains("Environment=\"SOLIDIFIED_TUI_DATA_DIR=/d\"\n"));
        assert!(!unit(Path::new("/b"), None).contains("Environment"));
    }

    #[test]
    fn plist_escapes() {
        let p = plist(Path::new("/a&b"), None, "/usr/bin", Path::new("/l"));
        assert!(p.contains("<string>/a&amp;b</string>"));
        assert!(!p.contains("SOLIDIFIED_TUI_DATA_DIR"));
    }
}
