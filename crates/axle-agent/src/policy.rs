//! Which apps axle may observe or drive. The decision is `axle_core::policy::decide` (pure,
//! unit-tested); this module adds the policy file, the session grants from Axle's prompt and
//! Menu Bar, and the checks `act` and the observe methods run.
//!
//! The policy file `~/Library/Application Support/axle/policy.json` is read here and never
//! written by any protocol method or MCP tool: `{"default_mode": "observe", "apps": {"TextEdit": "full"}}`.
//! Only direct human clicks reach the file writers: `write_always` from Axle's grant prompt
//! (`prompt.rs`) and `set_app_mode_human` from the native Menu Bar (`menubar.rs`).
//! Keys are bundle ids or app names, case-insensitive. Apps nobody granted are observe-only.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

pub use axle_core::policy::Mode;
use axle_core::policy::{self as core, File};
use axle_proto::{AppInfo, Button, PolicyEntry, PolicyResult, Step};

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileStamp {
    mtime: Option<SystemTime>,
    len: u64,
    ino: u64,
}

fn stamp_of(path: &Path) -> Option<FileStamp> {
    let m = std::fs::metadata(path).ok()?;
    Some(FileStamp { mtime: m.modified().ok(), len: m.len(), ino: m.ino() })
}

struct Cache {
    path: PathBuf,
    stamp: Option<FileStamp>,
    file: Option<File>,
    error: Option<String>,
}

static CACHE: Mutex<Option<Cache>> = Mutex::new(None);
static HUMAN_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Grants from Axle's prompt ("Allow for this session") or Menu Bar ("Temp 30m Full"):
/// app key, mode, expiry.
static SESSION: Mutex<Vec<(String, Mode, Instant)>> = Mutex::new(Vec::new());

/// How long "Allow for this session" / "Temp 30m Full" lasts.
pub const SESSION_GRANT: Duration = Duration::from_secs(30 * 60);

pub fn path() -> PathBuf {
    std::env::var_os("AXLE_POLICY").map(PathBuf::from).unwrap_or_else(|| axle_proto::paths::support_dir().join("policy.json"))
}

fn invalidate_cache() {
    *CACHE.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// The policy file, re-read when its path/mtime/size/inode changes. A malformed file counts as
/// `default_mode: observe` (fail closed) and is logged.
pub fn file() -> (Option<File>, Option<String>) {
    let p = path();
    let stamp = stamp_of(&p);
    let mut g = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(c) = g.as_ref() {
        if c.path == p && c.stamp == stamp {
            return (c.file.clone(), c.error.clone());
        }
    }
    let (file, error) = match stamp {
        None => (None, None),
        Some(_) => match std::fs::read_to_string(&p).map_err(|e| e.to_string()).and_then(|s| serde_json::from_str::<File>(&s).map_err(|e| e.to_string())) {
            Ok(f) => (Some(f), None),
            Err(e) => {
                crate::logf!("policy: {} is malformed ({e}); treating every app as observe", p.display());
                (Some(File { default_mode: Some("observe".into()), ..Default::default() }), Some(e))
            }
        },
    };
    *g = Some(Cache { path: p, stamp, file: file.clone(), error: error.clone() });
    (file, error)
}

pub fn keys_of(info: &AppInfo) -> Vec<&str> {
    let mut k = vec![info.name.as_str()];
    if let Some(b) = info.bundle_id.as_deref() {
        k.push(b);
    }
    k
}

/// Whether `info` is permanently on the compiled-in `HARD_DENY` list (cannot be elevated).
pub fn is_hard_denied(info: &AppInfo) -> bool {
    core::hard_denied(&keys_of(info)).is_some()
}

fn session() -> Vec<(String, Mode)> {
    let mut g = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    g.retain(|(_, _, until)| *until > now);
    g.iter().map(|(k, m, _)| (k.clone(), *m)).collect()
}

/// Record a temporary session grant with an explicit `ttl` (e.g. 30-min Temp grant from the
/// Menu Bar or grant prompt). Refuses `HARD_DENY` apps and zero TTLs, returning `false`.
pub fn grant_session_with_ttl(info: &AppInfo, mode: Mode, ttl: Duration) -> bool {
    if is_hard_denied(info) || ttl.is_zero() {
        return false;
    }
    let keys: Vec<String> = keys_of(info).into_iter().map(str::to_string).collect();
    let key = info.bundle_id.clone().unwrap_or_else(|| info.name.clone());
    let mut g = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    g.retain(|(k, _, until)| *until > now && !keys.iter().any(|x| k.eq_ignore_ascii_case(x)));
    g.push((key, mode, now + ttl));
    true
}

/// Record "Allow for this session" for an app (30 minutes).
pub fn grant_session(info: &AppInfo, mode: Mode) {
    let _ = grant_session_with_ttl(info, mode, SESSION_GRANT);
}

/// Revoke any active temporary session grant for `info`. Returns whether an entry was removed.
pub fn revoke_session(info: &AppInfo) -> bool {
    let keys: Vec<String> = keys_of(info).into_iter().map(str::to_string).collect();
    let mut g = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let before = g.len();
    let now = Instant::now();
    g.retain(|(k, _, until)| *until > now && !keys.iter().any(|x| k.eq_ignore_ascii_case(x)));
    g.len() < before
}

/// Remaining duration of an active temporary session grant for `info`, if any.
pub fn session_grant_remaining(info: &AppInfo) -> Option<(Mode, Duration)> {
    let keys = keys_of(info);
    let mut g = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    g.retain(|(_, _, until)| *until > now);
    g.iter()
        .find(|(k, _, _)| keys.iter().any(|x| k.eq_ignore_ascii_case(x)))
        .map(|(_, m, until)| (*m, until.saturating_duration_since(now)))
}

/// Human-click Menu Bar helper to persist an explicit trust mode (`Observe`, `Click`, `Full`, or
/// `Deny`) to `policy.json` atomically.
///
/// Safety invariants:
/// - Called ONLY from human clicks in `menubar.rs` — NEVER from MCP tools or agent RPC methods!
/// - Strictly refuses `HARD_DENY` apps (never lets hard-denied apps be elevated or modified).
/// - Also revokes any overlapping temporary session grant so lowering an app's mode takes effect
///   immediately instead of being shadowed by an older session grant.
pub fn set_app_mode_human(info: &AppInfo, mode: Mode) -> Result<PathBuf, String> {
    let p = path();
    let written = set_app_mode_human_at(&p, info, mode)?;
    revoke_session(info);
    invalidate_cache();
    crate::logf!("policy: menubar set {} = {} ({})", info.bundle_id.as_deref().unwrap_or(&info.name), mode.as_str(), written.display());
    Ok(written)
}

/// Pure-path atomic writer backing [`set_app_mode_human`] (testable without touching real config).
pub(crate) fn set_app_mode_human_at(p: &Path, info: &AppInfo, mode: Mode) -> Result<PathBuf, String> {
    if let Some(why) = core::hard_denied(&keys_of(info)) {
        return Err(format!("refused: {} is hard-denied ({why}) and cannot be changed", info.name));
    }
    let mut v: serde_json::Value = match std::fs::read_to_string(p) {
        Ok(s) => serde_json::from_str(&s).map_err(|e| format!("{} is malformed ({e}); not touching it", p.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => serde_json::json!({"default_mode": "observe", "apps": {}}),
        Err(e) => return Err(e.to_string()),
    };
    if let Some(parent) = p.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
    }
    let keys: Vec<String> = keys_of(info).into_iter().map(str::to_string).collect();
    let key = info.bundle_id.clone().unwrap_or_else(|| info.name.clone());
    let apps = v
        .as_object_mut()
        .ok_or("the policy file is not a JSON object")?
        .entry("apps")
        .or_insert_with(|| serde_json::json!({}));
    let apps = apps.as_object_mut().ok_or("`apps` in the policy file is not an object")?;
    // Remove any existing alias (bundle id OR name) so lowering/raising leaves a single entry.
    let stale_keys: Vec<String> = apps
        .keys()
        .filter(|k| keys.iter().any(|x| k.eq_ignore_ascii_case(x)))
        .cloned()
        .collect();
    for k in stale_keys {
        apps.remove(&k);
    }
    apps.insert(key, serde_json::Value::String(mode.as_str().into()));

    let seq = HUMAN_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let file_name = p.file_name().and_then(|n| n.to_str()).unwrap_or("policy.json");
    let tmp = p.with_file_name(format!(".{file_name}.{pid}.{seq}.tmp"));
    let json = serde_json::to_string_pretty(&v).map_err(|e| e.to_string())? + "\n";
    std::fs::write(&tmp, json.as_bytes()).map_err(|e| format!("{}: {e}", tmp.display()))?;
    if let Err(e) = std::fs::rename(&tmp, p) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("rename {} -> {}: {e}", tmp.display(), p.display()));
    }
    Ok(p.to_path_buf())
}

/// "Always allow" in the prompt: add or raise the app's entry in the policy file (keyed by
/// bundle id, else name), keeping everything else in the file. Never lowers an entry.
pub fn write_always(info: &AppInfo, mode: Mode) -> Result<PathBuf, String> {
    let p = path();
    let mut v: serde_json::Value = match std::fs::read_to_string(&p) {
        Ok(s) => serde_json::from_str(&s).map_err(|e| format!("{} is malformed ({e}); not touching it", p.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => serde_json::json!({"default_mode": "observe", "apps": {}}),
        Err(e) => return Err(e.to_string()),
    };
    let key = info.bundle_id.clone().unwrap_or_else(|| info.name.clone());
    let apps = v.as_object_mut().ok_or("the policy file is not a JSON object")?.entry("apps").or_insert_with(|| serde_json::json!({}));
    let apps = apps.as_object_mut().ok_or("`apps` in the policy file is not an object")?;
    let existing = apps.iter().find(|(k, _)| k.eq_ignore_ascii_case(&key)).map(|(k, m)| (k.clone(), m.as_str().and_then(Mode::parse)));
    if let Some((k, Some(m))) = &existing {
        if *m >= mode {
            return Ok(p);
        }
        apps.remove(k);
    } else if let Some((k, None)) = &existing {
        apps.remove(k);
    }
    apps.insert(key, serde_json::Value::String(mode.as_str().into()));
    let tmp = p.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(&v).unwrap() + "\n").map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &p).map_err(|e| e.to_string())?;
    Ok(p)
}

/// The mode and the reason for it.
pub fn decide(info: &AppInfo) -> (Mode, String) {
    let (f, _) = file();
    core::decide(&keys_of(info), f.as_ref(), &session())
}

pub fn mode_for(info: &AppInfo) -> Mode {
    decide(info).0
}

/// The weakest mode a step needs.
pub fn needs(step: &Step) -> Mode {
    match step {
        Step::Wait { .. } | Step::WaitFor { .. } | Step::WaitForChange { .. } | Step::Read { .. } => Mode::Observe,
        Step::Press { .. } | Step::Focus { .. } | Step::Scroll { .. } | Step::Raise { .. } => Mode::Click,
        Step::Click { button, count, modifiers, .. } => {
            if *button == Button::Left && modifiers.is_empty() && *count <= 2 {
                Mode::Click
            } else {
                Mode::Full
            }
        }
        _ => Mode::Full,
    }
}

/// The strongest mode any step of a batch needs, and the first step needing it.
pub fn batch_needs(steps: &[Step]) -> Option<(usize, Mode)> {
    steps.iter().enumerate().map(|(k, s)| (k, needs(s))).fold(None, |best, (k, m)| match best {
        Some((_, bm)) if bm >= m => best,
        _ => Some((k, m)),
    })
}

pub fn check_step(info: &AppInfo, step: &Step) -> Result<(), String> {
    let (mode, why) = decide(info);
    let need = needs(step);
    if mode >= need {
        Ok(())
    } else {
        Err(format!("policy: {} is in {} mode ({why}); `{}` needs {}", info.name, mode.as_str(), step.op(), need.as_str()))
    }
}

pub fn check_observe(info: &AppInfo) -> Result<Mode, String> {
    let (mode, why) = decide(info);
    if mode >= Mode::Observe {
        Ok(mode)
    } else {
        Err(format!("policy: {} is denied ({why})", info.name))
    }
}

pub fn result() -> PolicyResult {
    let (f, err) = file();
    let mut entries: Vec<PolicyEntry> = core::HARD_DENY.iter().map(|(b, why)| PolicyEntry { app: b.to_string(), mode: "deny".into(), why: format!("always: {why}") }).collect();
    entries.extend(core::DEFAULTS.iter().map(|(b, m, why)| PolicyEntry { app: b.to_string(), mode: m.as_str().into(), why: format!("default: {why}") }));
    if let Some(f) = &f {
        entries.extend(f.apps.iter().map(|(k, m)| PolicyEntry { app: k.clone(), mode: m.clone(), why: "policy file".into() }));
    }
    entries.extend(session().into_iter().map(|(k, m)| PolicyEntry { app: k, mode: m.as_str().into(), why: "granted for this session in Axle's prompt".into() }));
    let default_mode = f.as_ref().and_then(|f| f.default_mode.clone()).unwrap_or_else(|| core::BUILTIN_DEFAULT.as_str().into());
    let mut path = path().display().to_string();
    if let Some(e) = err {
        path = format!("{path} (malformed: {e}; failing closed)");
    } else if f.is_none() {
        path = format!("{path} (absent)");
    }
    PolicyResult { path, default_mode, entries }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::UNIX_EPOCH;

    fn temp_policy_path(tag: &str) -> PathBuf {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        std::env::temp_dir()
            .join(format!("axle-policy-human-{}-{}-{nanos}", std::process::id(), tag))
            .join("policy.json")
    }

    fn app(name: &str, bundle: Option<&str>) -> AppInfo {
        AppInfo { name: name.into(), pid: 100, bundle_id: bundle.map(str::to_string) }
    }

    #[test]
    fn set_app_mode_human_refuses_hard_deny_and_atomically_updates_normal_apps() {
        let p = temp_policy_path("trust");
        let dir = p.parent().unwrap().to_path_buf();

        // HARD_DENY apps (by bundle ID or name) MUST be refused without creating or touching file.
        for denied in [
            app("System Settings", Some("com.apple.systempreferences")),
            app("1Password", Some("com.1password.1password")),
            app("Keychain Access", Some("com.apple.keychainaccess")),
            app("Antigravity", Some("com.google.antigravity")),
            app("Axle", Some("com.orellius.axle.agent")),
            app("SecurityAgent", None),
        ] {
            assert!(is_hard_denied(&denied));
            let err = set_app_mode_human_at(&p, &denied, Mode::Full).unwrap_err();
            assert!(err.contains("hard-denied"), "unexpected error: {err}");
            assert!(!grant_session_with_ttl(&denied, Mode::Full, Duration::from_secs(60)));
        }
        assert!(!p.exists(), "refused HARD_DENY write must not create policy.json");

        // Normal app: creates file atomically, raises & lowers mode cleanly, deduplicates aliases.
        let te = app("TextEdit", Some("com.apple.TextEdit"));
        assert!(!is_hard_denied(&te));
        set_app_mode_human_at(&p, &te, Mode::Full).unwrap();
        let f1: File = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(core::decide(&keys_of(&te), Some(&f1), &[]).0, Mode::Full);

        // Lower back to Click, then Observe; ensure no leftover .tmp files.
        set_app_mode_human_at(&p, &te, Mode::Click).unwrap();
        let f2: File = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(core::decide(&keys_of(&te), Some(&f2), &[]).0, Mode::Click);

        // Pre-existing name-keyed alias ("TextEdit": "full") gets replaced when bundle id is set to Observe.
        std::fs::write(&p, r#"{"default_mode":"observe","apps":{"TextEdit":"full","Finder":"click"}}"#).unwrap();
        set_app_mode_human_at(&p, &te, Mode::Observe).unwrap();
        let raw = std::fs::read_to_string(&p).unwrap();
        let f3: File = serde_json::from_str(&raw).unwrap();
        assert_eq!(core::decide(&keys_of(&te), Some(&f3), &[]).0, Mode::Observe);
        assert_eq!(f3.apps.get("Finder").map(String::as_str), Some("click"), "unrelated entries preserved");
        assert!(!f3.apps.contains_key("TextEdit"), "stale name alias must be deduplicated");

        let leftover_tmps: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftover_tmps.is_empty(), "atomic write must not leave .tmp files");

        // Malformed policy.json is never clobbered.
        std::fs::write(&p, "{malformed").unwrap();
        assert!(set_app_mode_human_at(&p, &te, Mode::Click).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_grant_with_ttl_and_revoke_lifecycle() {
        let info = app("UnitTestSessionApp", Some("com.example.axle.unittest.session"));
        assert!(!revoke_session(&info));
        assert!(session_grant_remaining(&info).is_none());

        // Zero TTL refused.
        assert!(!grant_session_with_ttl(&info, Mode::Full, Duration::ZERO));

        // Positive TTL grants and reports remaining time.
        assert!(grant_session_with_ttl(&info, Mode::Full, Duration::from_secs(1800)));
        let (mode, rem) = session_grant_remaining(&info).unwrap();
        assert_eq!(mode, Mode::Full);
        assert!(rem > Duration::from_secs(1700) && rem <= Duration::from_secs(1800));

        // Revoking removes it cleanly.
        assert!(revoke_session(&info));
        assert!(session_grant_remaining(&info).is_none());
        assert!(!revoke_session(&info));
    }

    #[test]
    fn wait_for_change_needs_observe_mode() {
        use axle_proto::WatchKind;

        let watches = [
            WatchKind::TextAppear { text: "Build Succeeded".into() },
            WatchKind::TextDisappear { text: "Exporting...".into() },
            WatchKind::PixelsIdle { quiet_ms: 500 },
            WatchKind::PixelsChanged { min_area_ratio: 0.05 },
            WatchKind::AxChanged,
        ];
        let steps: Vec<Step> = watches
            .into_iter()
            .map(|watch| Step::WaitForChange { watch, timeout_ms: Some(15_000) })
            .collect();

        for step in &steps {
            assert_eq!(needs(step), Mode::Observe, "WaitForChange must require Observe mode only");
        }
        assert_eq!(batch_needs(&steps), Some((0, Mode::Observe)));

        // Mixed batch escalates to the stronger step (Click for Press).
        let mixed = vec![
            steps[0].clone(),
            Step::Press {
                target: axle_proto::Target::Point { x: 10.0, y: 10.0 },
                front: false,
            },
        ];
        assert_eq!(batch_needs(&mixed), Some((1, Mode::Click)));

        // HARD_DENY apps remain strictly refused even for Observe-only WaitForChange steps.
        let denied = app("1Password", Some("com.1password.1password"));
        assert!(check_step(&denied, &steps[0]).is_err());
    }
}
