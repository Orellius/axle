//! Install and uninstall the LaunchAgent that keeps `Axle.app`'s agent running in the user's
//! GUI session. launchd starts the bundle's executable directly; TCC still attributes the
//! process to Axle.app (verified 2026-11-25 with the spike app: both grants read true).

use std::path::Path;
use std::process::Command;

use axle_proto::paths;

pub fn uid() -> u32 {
    unsafe { libc::getuid() }
}

pub fn domain() -> String {
    format!("gui/{}", uid())
}

pub fn service() -> String {
    format!("{}/{}", domain(), paths::LAUNCH_AGENT_LABEL)
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

pub fn plist(agent_exe: &Path, log_dir: &Path) -> String {
    let exe = xml_escape(&agent_exe.display().to_string());
    let out = xml_escape(&log_dir.join("agent.stdout.log").display().to_string());
    let err = xml_escape(&log_dir.join("agent.stderr.log").display().to_string());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{label}</string>
  <key>ProgramArguments</key>
  <array><string>{exe}</string><string>serve</string></array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>
  <key>ThrottleInterval</key><integer>10</integer>
  <key>ProcessType</key><string>Interactive</string>
  <key>LimitLoadToSessionType</key><string>Aqua</string>
  <key>AssociatedBundleIdentifiers</key><array><string>{bundle}</string></array>
  <key>StandardOutPath</key><string>{out}</string>
  <key>StandardErrorPath</key><string>{err}</string>
</dict>
</plist>
"#,
        label = paths::LAUNCH_AGENT_LABEL,
        bundle = paths::BUNDLE_ID,
    )
}

/// `launchctl print` succeeds: the service is loaded. Returns its pid when running.
pub fn status() -> Option<Option<u32>> {
    let out = Command::new("launchctl")
        .args(["print", &service()])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let pid = text
        .lines()
        .find_map(|l| l.trim().strip_prefix("pid = "))
        .and_then(|p| p.trim().parse().ok());
    Some(pid)
}

fn launchctl(args: &[&str]) -> Result<(), String> {
    let out = Command::new("launchctl")
        .args(args)
        .output()
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "launchctl {} failed: {}{}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim(),
            String::from_utf8_lossy(&out.stdout).trim()
        ))
    }
}

pub fn install() -> Result<(), String> {
    let exe = paths::agent_exe();
    if !exe.exists() {
        return Err(format!(
            "{} is missing; build it with tools/build-app.sh",
            exe.display()
        ));
    }
    let log_dir = paths::log_dir();
    std::fs::create_dir_all(&log_dir).map_err(|e| e.to_string())?;
    let p = paths::launch_agent_plist();
    std::fs::create_dir_all(p.parent().unwrap()).map_err(|e| e.to_string())?;
    if status().is_some() {
        launchctl(&["bootout", &service()])?;
        wait_unloaded();
    }
    std::fs::write(&p, plist(&exe, &log_dir)).map_err(|e| e.to_string())?;
    launchctl(&["bootstrap", &domain(), &p.display().to_string()])?;
    Ok(())
}

fn wait_unloaded() {
    for _ in 0..50 {
        if status().is_none() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// Stops the agent and removes the plist. Leaves Axle.app, its grants and the logs.
pub fn uninstall() -> Result<bool, String> {
    let was_loaded = status().is_some();
    if was_loaded {
        launchctl(&["bootout", &service()])?;
        wait_unloaded();
    }
    let p = paths::launch_agent_plist();
    let had_plist = p.exists();
    if had_plist {
        std::fs::remove_file(&p).map_err(|e| e.to_string())?;
    }
    // Remove the socket only if nothing answers on it (an agent started by hand may still serve).
    let sock = paths::socket();
    if std::os::unix::net::UnixStream::connect(&sock).is_err() {
        let _ = std::fs::remove_file(&sock);
    }
    Ok(was_loaded || had_plist)
}

/// `kickstart -k`: restart the running agent (after a rebuild).
pub fn restart() -> Result<(), String> {
    launchctl(&["kickstart", "-k", &service()])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plist_is_well_formed_and_escaped() {
        let p = plist(
            Path::new("/Users/a&b/Applications/Axle.app/Contents/MacOS/axle-agent"),
            Path::new("/tmp/logs"),
        );
        assert!(p.contains(
            "<string>/Users/a&amp;b/Applications/Axle.app/Contents/MacOS/axle-agent</string>"
        ));
        assert!(p.contains("<string>serve</string>"));
        assert!(p.contains(paths::LAUNCH_AGENT_LABEL));
        assert!(p.contains("<key>SuccessfulExit</key><false/>"));
        assert_eq!(p.matches("<dict>").count(), p.matches("</dict>").count());
    }
}
