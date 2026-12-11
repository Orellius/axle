//! `axle doctor`: every link from the signing identity to a live AX walk, each with a fix.

use std::process::Command;
use std::time::Duration;

use axle_core::prefs::{
    load_from_path, resolve_cursor_overlay, resolve_live_narration, resolve_smart_bg_pointer,
};
use axle_proto::{method, paths, Client, Hello, PROTOCOL_VERSION};

use crate::launchagent;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Level {
    Ok,
    Info,
    Warn,
    Fail,
}

struct Report {
    fails: usize,
    warns: usize,
}

impl Report {
    fn line(&mut self, level: Level, what: &str, detail: &str, fix: &str) {
        let tag = match level {
            Level::Ok => "ok  ",
            Level::Info => "info",
            Level::Warn => {
                self.warns += 1;
                "warn"
            }
            Level::Fail => {
                self.fails += 1;
                "FAIL"
            }
        };
        println!("{tag} {what}: {detail}");
        if matches!(level, Level::Warn | Level::Fail) && !fix.is_empty() {
            println!("     fix: {fix}");
        }
    }
}

/// Check Antigravity plugin installation (`~/.gemini/config/plugins/axle/plugin.json`) cleanly
/// without penalizing users who connect Axle from another MCP client.
fn classify_antigravity_plugin(
    plugins_dir_exists: bool,
    plugin_json: Option<&str>,
    mcp: &std::path::Path,
) -> (Level, &'static str, String, &'static str) {
    if plugin_json.is_some_and(|s| s.contains("\"axle\"")) {
        (
            Level::Ok,
            "Antigravity plugin",
            "axle is installed (~/.gemini/config/plugins/axle)".into(),
            "",
        )
    } else if plugins_dir_exists {
        (
            Level::Warn,
            "Antigravity plugin",
            "axle is not installed in Antigravity (optional if using another MCP client)".into(),
            "cp -R plugin ~/.gemini/config/plugins/axle",
        )
    } else {
        (
            Level::Info,
            "MCP client plugins",
            format!(
                "Antigravity plugins dir not detected (optional); point any MCP client at {}",
                mcp.display()
            ),
            "",
        )
    }
}

fn run(cmd: &str, args: &[&str]) -> (bool, String) {
    match Command::new(cmd).args(args).output() {
        Ok(o) => (
            o.status.success(),
            format!(
                "{}{}",
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr)
            ),
        ),
        Err(e) => (false, e.to_string()),
    }
}

/// Start the MCP server, send initialize and tools/list, and return its version and tool count.
fn mcp_handshake(exe: &std::path::Path) -> Result<(String, usize), String> {
    use std::io::{BufRead, BufReader, Write};
    use std::process::Stdio;
    let mut child = Command::new(exe)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    let mut stdin = child.stdin.take().ok_or("no stdin")?;
    let msgs = [
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "axle-doctor", "version": "0"}}}),
        serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
    ];
    for m in &msgs {
        writeln!(stdin, "{m}").map_err(|e| e.to_string())?;
    }
    drop(stdin);
    let out = BufReader::new(child.stdout.take().ok_or("no stdout")?);
    let (mut version, mut tools) = (None, None);
    for line in out.lines().map_while(Result::ok) {
        let v: serde_json::Value =
            serde_json::from_str(&line).map_err(|e| format!("not JSON-RPC: {e}"))?;
        match v["id"].as_i64() {
            Some(1) => version = v["result"]["serverInfo"]["version"].as_str().map(str::to_string),
            Some(2) => tools = v["result"]["tools"].as_array().map(Vec::len),
            _ => {}
        }
    }
    let _ = child.wait();
    match (version, tools) {
        (Some(v), Some(t)) => Ok((v, t)),
        _ => Err("did not answer initialize and tools/list".into()),
    }
}

/// Returns the process exit code: 0 all good, 1 something failed.
pub fn doctor() -> i32 {
    let mut r = Report { fails: 0, warns: 0 };
    let app = paths::app();

    // 1. signing identity
    let (_, ids) = run("security", &["find-identity", "-v", "-p", "codesigning"]);
    if ids.contains(paths::SIGN_IDENTITY) {
        r.line(Level::Ok, "signing identity", paths::SIGN_IDENTITY, "");
    } else {
        r.line(
            Level::Fail,
            "signing identity",
            &format!("{:?} not in the keychain", paths::SIGN_IDENTITY),
            "create a local code-signing cert named \"Axle Local Signing\" (see README.md)",
        );
    }

    // 2. app bundle and signature
    if !paths::agent_exe().exists() {
        r.line(
            Level::Fail,
            "app",
            &format!("{} missing", paths::agent_exe().display()),
            "tools/build-app.sh",
        );
    } else {
        let app_s = app.display().to_string();
        let (ok, out) = run("codesign", &["--verify", "--strict", &app_s]);
        if ok {
            r.line(Level::Ok, "app signature", &app_s, "");
        } else {
            r.line(Level::Fail, "app signature", out.trim(), "tools/build-app.sh");
        }
        let (_, req) = run("codesign", &["-d", "-r-", &app_s]);
        let pinned =
            req.contains(&format!("identifier \"{}\"", paths::BUNDLE_ID)) && req.contains("certificate");
        if pinned {
            r.line(
                Level::Ok,
                "designated requirement",
                "pinned to bundle id + certificate (grants survive rebuilds)",
                "",
            );
        } else {
            r.line(
                Level::Fail,
                "designated requirement",
                "not pinned to the certificate; grants would drop on rebuild",
                "rebuild with tools/build-app.sh (identity, not ad-hoc)",
            );
        }
    }

    // 3. LaunchAgent
    let plist = paths::launch_agent_plist();
    let serving_pid = Client::connect(&paths::socket(), Duration::from_secs(5))
        .and_then(|mut c| c.call::<_, Hello>(method::HELLO, &serde_json::json!({})))
        .ok()
        .map(|h| h.pid);
    match launchagent::status() {
        Some(Some(pid)) if serving_pid.is_some_and(|s| s != pid) => r.line(
            Level::Warn,
            "LaunchAgent",
            &format!(
                "running (pid {pid}) but waiting: a hand-started agent (pid {}) holds the socket",
                serving_pid.unwrap()
            ),
            "quit the hand-started agent (`kill <pid>`); the LaunchAgent takes over within 3 s",
        ),
        Some(Some(pid)) => r.line(
            Level::Ok,
            "LaunchAgent",
            &format!("{} running, pid {pid}", paths::LAUNCH_AGENT_LABEL),
            "",
        ),
        Some(None) if serving_pid.is_some() => r.line(
            Level::Fail,
            "LaunchAgent",
            &format!(
                "loaded but not running; a hand-started agent (pid {}) holds the socket",
                serving_pid.unwrap()
            ),
            "quit the hand-started agent (`kill <pid>`), then `axle restart`",
        ),
        Some(None) => r.line(
            Level::Fail,
            "LaunchAgent",
            "loaded but not running",
            "check ~/Library/Logs/axle/agent.log, then `axle install`",
        ),
        None if plist.exists() => r.line(
            Level::Fail,
            "LaunchAgent",
            "plist present but not loaded",
            "axle install",
        ),
        None => r.line(Level::Fail, "LaunchAgent", "not installed", "axle install"),
    }

    // 4. socket + hello
    let sock = paths::socket();
    match Client::connect(&sock, Duration::from_secs(5))
        .and_then(|mut c| c.call::<_, Hello>(method::HELLO, &serde_json::json!({})))
    {
        Ok(h) => {
            if h.protocol == PROTOCOL_VERSION {
                r.line(
                    Level::Ok,
                    "agent",
                    &format!(
                        "protocol {} version {} pid {}",
                        h.protocol, h.agent_version, h.pid
                    ),
                    "",
                );
            } else {
                r.line(
                    Level::Fail,
                    "agent",
                    &format!("protocol {} but this CLI speaks {PROTOCOL_VERSION}", h.protocol),
                    "tools/build-app.sh && axle restart",
                );
            }
            if h.exe != paths::agent_exe().display().to_string() {
                r.line(
                    Level::Warn,
                    "agent exe",
                    &format!("{} (expected {})", h.exe, paths::agent_exe().display()),
                    "axle install",
                );
            }
            if h.grants.accessibility {
                r.line(Level::Ok, "Accessibility grant", "granted", "");
            } else {
                r.line(Level::Fail, "Accessibility grant", "missing", "System Settings → Privacy & Security → Accessibility → turn on Axle (or `axle request-grants`)");
            }
            if h.grants.screen_recording {
                r.line(Level::Ok, "Screen Recording grant", "granted", "");
            } else {
                r.line(Level::Warn, "Screen Recording grant", "missing (needed for captures and OCR)", "System Settings → Privacy & Security → Screen & System Audio Recording → turn on Axle");
            }
        }
        Err(e) => r.line(
            Level::Fail,
            "agent",
            &format!("{} : {e}", sock.display()),
            "axle install; then see ~/Library/Logs/axle/agent.log",
        ),
    }

    // 5. the MCP server the plugin launches: answers initialize and lists its tools
    let mcp = paths::bin_dir().join("axle-mcp");
    if !mcp.exists() {
        r.line(
            Level::Fail,
            "MCP server",
            &format!("{} missing", mcp.display()),
            "tools/build-app.sh",
        );
    } else {
        match mcp_handshake(&mcp) {
            Ok((version, tools)) if version == env!("CARGO_PKG_VERSION") => r.line(
                Level::Ok,
                "MCP server",
                &format!("{} answers: version {version}, {tools} tools", mcp.display()),
                "",
            ),
            Ok((version, _)) => r.line(
                Level::Warn,
                "MCP server",
                &format!(
                    "{} is version {version}, this CLI {}",
                    mcp.display(),
                    env!("CARGO_PKG_VERSION")
                ),
                "tools/build-app.sh",
            ),
            Err(e) => r.line(
                Level::Fail,
                "MCP server",
                &format!("{}: {e}", mcp.display()),
                "tools/build-app.sh; then see ~/Library/Logs/axle/mcp.log",
            ),
        }
    }

    // 6. optional Antigravity plugin (read-only check; never fails other MCP clients)
    let plugins_dir = paths::home().join(".gemini/config/plugins");
    let plugin_json = std::fs::read_to_string(plugins_dir.join("axle/plugin.json")).ok();
    let (lvl, what, detail, fix) =
        classify_antigravity_plugin(plugins_dir.exists(), plugin_json.as_deref(), &mcp);
    r.line(lvl, what, &detail, fix);

    // 7. user preferences (mode, cursor overlay, live narration, smart bg pointer)
    let prefs_path = paths::prefs();
    let loaded = load_from_path(&prefs_path);
    let env_ov = std::env::var("AXLE_OVERLAY").ok();
    let env_nar = std::env::var("AXLE_NARRATION").ok();
    let env_bg = std::env::var("AXLE_BG_POINTER").ok();
    let effective_ov = resolve_cursor_overlay(loaded.prefs.cursor_overlay, env_ov.as_deref());
    let effective_nar = resolve_live_narration(loaded.prefs.live_narration, env_nar.as_deref());
    let effective_bg = resolve_smart_bg_pointer(loaded.prefs.smart_bg_pointer, env_bg.as_deref());
    let prefs_detail = format!(
        "use_mode={} ({}), cursor_overlay={}{}, live_narration={}{}, smart_bg_pointer={}{} [{}]",
        loaded.prefs.use_mode.as_str(),
        loaded.prefs.use_mode.label(),
        if effective_ov { "on" } else { "off" },
        match env_ov {
            Some(v) if effective_ov != loaded.prefs.cursor_overlay => format!(" via AXLE_OVERLAY={v}"),
            _ => String::new(),
        },
        if effective_nar { "on" } else { "off" },
        match env_nar {
            Some(v) if effective_nar != loaded.prefs.live_narration =>
                format!(" via AXLE_NARRATION={v}"),
            _ => String::new(),
        },
        if effective_bg { "on" } else { "off" },
        match env_bg {
            Some(v) if effective_bg != loaded.prefs.smart_bg_pointer =>
                format!(" via AXLE_BG_POINTER={v}"),
            _ => String::new(),
        },
        prefs_path.display()
    );
    if let Some(err) = loaded.error {
        r.line(
            Level::Warn,
            "preferences",
            &format!(
                "{} is malformed ({err}); falling back to {prefs_detail}",
                prefs_path.display()
            ),
            "run `axle mode background` or `axle mode front` to rewrite prefs.json",
        );
    } else {
        r.line(Level::Ok, "preferences", &prefs_detail, "");
    }

    // 8. logs
    let log_dir = paths::log_dir();
    match std::fs::create_dir_all(&log_dir) {
        Ok(()) => r.line(Level::Ok, "logs", &log_dir.display().to_string(), ""),
        Err(e) => r.line(Level::Fail, "logs", &format!("{}: {e}", log_dir.display()), ""),
    }

    println!();
    if r.fails == 0 {
        println!(
            "axle doctor: all checks passed{}",
            if r.warns > 0 {
                format!(" ({} warning(s))", r.warns)
            } else {
                String::new()
            }
        );
        0
    } else {
        println!("axle doctor: {} check(s) failed", r.fails);
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn antigravity_plugin_check_is_ok_when_installed_warn_when_missing_and_info_otherwise() {
        let mcp = Path::new("/tmp/axle-mcp");
        let (lvl, what, _, _) =
            classify_antigravity_plugin(true, Some(r#"{"name":"axle","version":"0.2.0"}"#), mcp);
        assert_eq!(lvl, Level::Ok);
        assert_eq!(what, "Antigravity plugin");

        let (lvl, _, detail, fix) = classify_antigravity_plugin(true, None, mcp);
        assert_eq!(lvl, Level::Warn);
        assert!(detail.contains("optional"));
        assert!(fix.contains("plugins/axle"));

        let (lvl, _, detail, fix) = classify_antigravity_plugin(false, None, mcp);
        assert_eq!(lvl, Level::Info);
        assert!(detail.contains("/tmp/axle-mcp"));
        assert!(fix.is_empty());
    }
}
