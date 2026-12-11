//! Fixed socket, support, cache, and log paths for Axle.

//! Fixed locations. The bundle id and app path are frozen: TCC grants stick to them.
use std::path::{Path, PathBuf};

pub const BUNDLE_ID: &str = "com.orellius.axle.agent";
pub const LAUNCH_AGENT_LABEL: &str = "com.orellius.axle.agent";
pub const SIGN_IDENTITY: &str = "Axle Local Signing";
pub const AGENT_EXE: &str = "axle-agent";

pub fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").expect("HOME is not set"))
}
/// `~/Applications/Axle.app`, or `$AXLE_APP`.
pub fn app() -> PathBuf {
    std::env::var_os("AXLE_APP")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join("Applications/Axle.app"))
}
pub fn agent_exe() -> PathBuf {
    app().join("Contents/MacOS").join(AGENT_EXE)
}
/// `~/Library/Application Support/axle`, owner-only.
pub fn support_dir() -> PathBuf {
    home().join("Library/Application Support/axle")
}
/// `~/Library/Application Support/axle/axle.sock`, or `$AXLE_SOCKET`.
/// Where tools/build-app.sh installs `axle-mcp` and `axle` (the plugin's launcher looks here).
pub fn bin_dir() -> PathBuf {
    support_dir().join("bin")
}
/// Saved replays (`run {save}`): `~/Library/Application Support/axle/recordings`, or
/// `$AXLE_RECORDINGS`.
pub fn recordings_dir() -> PathBuf {
    std::env::var_os("AXLE_RECORDINGS")
        .map(PathBuf::from)
        .unwrap_or_else(|| support_dir().join("recordings"))
}

pub fn socket() -> PathBuf {
    std::env::var_os("AXLE_SOCKET")
        .map(PathBuf::from)
        .unwrap_or_else(|| support_dir().join("axle.sock"))
}
/// Session capability file paired with a socket path (`$AXLE_SESSION_CAP`, else sibling
/// `session.cap` in the same 0700 directory as the socket).
pub fn session_cap_for_socket(socket_path: &Path) -> PathBuf {
    if let Some(p) = std::env::var_os("AXLE_SESSION_CAP") {
        return PathBuf::from(p);
    }
    socket_path
        .parent()
        .map(|d| d.join("session.cap"))
        .unwrap_or_else(|| support_dir().join("session.cap"))
}
/// Default session capability path for the active socket.
pub fn session_cap() -> PathBuf {
    session_cap_for_socket(&socket())
}
/// User UI/mode preferences: `~/Library/Application Support/axle/prefs.json`, or `$AXLE_PREFS`.
/// Strictly separate from `policy.json` (which only `prompt.rs` may write).
pub fn prefs() -> PathBuf {
    std::env::var_os("AXLE_PREFS")
        .map(PathBuf::from)
        .unwrap_or_else(|| support_dir().join("prefs.json"))
}
/// `~/Library/Logs/axle`. axle appends here and never deletes.
pub fn log_dir() -> PathBuf {
    home().join("Library/Logs/axle")
}
pub fn launch_agent_plist() -> PathBuf {
    home()
        .join("Library/LaunchAgents")
        .join(format!("{LAUNCH_AGENT_LABEL}.plist"))
}
