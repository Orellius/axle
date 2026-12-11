//! Persistent user preferences for Axle's interaction mode and visual cursor overlay.
//!
//! Stored in a dedicated file (`~/Library/Application Support/axle/prefs.json`, overrideable
//! with `AXLE_PREFS` for tests), strictly separate from `policy.json` (which keeps `prompt.rs`
//! as its sole writer per the M4 safety invariant).
//!
//! `prefs.json` is NEVER writable via any MCP tool or agent JSON-RPC method — only by direct
//! user interaction (Menu Bar clicks in `Axle.app` or local `axle` CLI commands).

use std::fmt;
use std::path::Path;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

/// How Axle schedules focus and foreground fallback during `act` batches.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UseMode {
    /// Default: protect the user's active focus. Uses semantic AX + background keyboard
    /// (`SLEventPostToPid`) + `UserIdleGuard`-gated fallback (refuses unrequested foreground
    /// steals while the user is actively typing or moving the mouse).
    #[default]
    Background,
    /// User-selected Front Use: Axle may bring target windows forward directly under
    /// `ActivationLease` without `UserIdleGuard` refusals (still enforcing `policy.json`,
    /// secure fields, Esc kill switch, occlusion checks, and cursor/clipboard hygiene).
    Front,
}

impl UseMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            UseMode::Background => "background",
            UseMode::Front => "front",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            UseMode::Background => "Background Use",
            UseMode::Front => "Front Use",
        }
    }

    pub const fn short_label(self) -> &'static str {
        match self {
            UseMode::Background => "Background",
            UseMode::Front => "Front",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "background" | "bg" => Some(UseMode::Background),
            "front" | "foreground" | "fg" => Some(UseMode::Front),
            _ => None,
        }
    }
}

impl fmt::Display for UseMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for UseMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| format!("unknown mode {s:?}: expected `background` or `front`"))
    }
}

const fn default_cursor_overlay() -> bool {
    true
}

const fn default_live_narration() -> bool {
    true
}

const fn default_smart_bg_pointer() -> bool {
    true
}

const fn default_screen_glow() -> bool {
    false
}

/// Persisted user preferences (`prefs.json`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Prefs {
    #[serde(default)]
    pub use_mode: UseMode,
    #[serde(default = "default_cursor_overlay")]
    pub cursor_overlay: bool,
    #[serde(default = "default_live_narration")]
    pub live_narration: bool,
    #[serde(default = "default_smart_bg_pointer")]
    pub smart_bg_pointer: bool,
    #[serde(default = "default_screen_glow")]
    pub screen_glow: bool,
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            use_mode: UseMode::Background,
            cursor_overlay: true,
            live_narration: true,
            smart_bg_pointer: true,
            screen_glow: false,
        }
    }
}

impl Prefs {
    pub fn parse_json(s: &str) -> Result<Self, String> {
        serde_json::from_str::<Prefs>(s).map_err(|e| e.to_string())
    }

    pub fn to_pretty_json(&self) -> String {
        let mut s = serde_json::to_string_pretty(self).expect("Prefs serialization cannot fail");
        s.push('\n');
        s
    }
}

/// Parse an on/off boolean toggle value (`on|true|1|yes` vs `off|false|0|no`).
pub fn parse_toggle(s: &str) -> Option<bool> {
    match s.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "1" | "yes" => Some(true),
        "off" | "false" | "0" | "no" => Some(false),
        _ => None,
    }
}

/// Resolve effective cursor overlay visibility combining persisted preference with optional
/// `AXLE_OVERLAY` environment override (e.g. `AXLE_OVERLAY=0` disables overlays for benchmarks).
pub fn resolve_cursor_overlay(pref_enabled: bool, env_override: Option<&str>) -> bool {
    match env_override.and_then(parse_toggle) {
        Some(v) => v,
        None => pref_enabled,
    }
}

/// Resolve effective live step narration visibility combining persisted preference with optional
/// `AXLE_NARRATION` environment override.
pub fn resolve_live_narration(pref_enabled: bool, env_override: Option<&str>) -> bool {
    match env_override.and_then(parse_toggle) {
        Some(v) => v,
        None => pref_enabled,
    }
}

/// Resolve effective Smart Background Pointer (S9b) state combining persisted preference with
/// optional `AXLE_BG_POINTER` environment override.
pub fn resolve_smart_bg_pointer(pref_enabled: bool, env_override: Option<&str>) -> bool {
    match env_override.and_then(parse_toggle) {
        Some(v) => v,
        None => pref_enabled,
    }
}

/// Resolve effective Screen Edge Glow overlay state combining persisted preference with optional
/// `AXLE_SCREEN_GLOW` (or `AXLE_OVERLAY=0`) environment override.
pub fn resolve_screen_glow(
    pref_enabled: bool,
    env_override: Option<&str>,
    overlay_override: Option<&str>,
) -> bool {
    if overlay_override.and_then(parse_toggle) == Some(false) {
        return false;
    }
    match env_override.and_then(parse_toggle) {
        Some(v) => v,
        None => pref_enabled,
    }
}

/// Outcome of loading `prefs.json` from disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrefsLoad {
    pub prefs: Prefs,
    pub exists: bool,
    pub error: Option<String>,
}

/// Load preferences from `path`. Missing or malformed files safely fall back to
/// [`Prefs::default()`] (`Background` + `cursor_overlay: true`); parse/read errors are returned
/// in `error` so callers can warn without crashing or weakening defaults.
pub fn load_from_path(path: &Path) -> PrefsLoad {
    match std::fs::read_to_string(path) {
        Ok(s) => match Prefs::parse_json(&s) {
            Ok(prefs) => PrefsLoad {
                prefs,
                exists: true,
                error: None,
            },
            Err(e) => PrefsLoad {
                prefs: Prefs::default(),
                exists: true,
                error: Some(e),
            },
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => PrefsLoad {
            prefs: Prefs::default(),
            exists: false,
            error: None,
        },
        Err(e) => PrefsLoad {
            prefs: Prefs::default(),
            exists: false,
            error: Some(e.to_string()),
        },
    }
}

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Atomically persist `prefs` to `path` via sibling temp file + rename.
/// Creates parent directories as needed.
pub fn save_to_path(path: &Path, prefs: &Prefs) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("prefs.json");
    let tmp = path.with_file_name(format!(".{file_name}.{pid}.{seq}.tmp"));
    let json = prefs.to_pretty_json();
    std::fs::write(&tmp, json.as_bytes()).map_err(|e| format!("{}: {e}", tmp.display()))?;
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("rename {} -> {}: {e}", tmp.display(), path.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_prefs_path(tag: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        std::env::temp_dir()
            .join(format!("axle-prefs-test-{}-{}-{nanos}", std::process::id(), tag))
            .join("prefs.json")
    }

    #[test]
    fn defaults_and_mode_parsing() {
        assert_eq!(
            Prefs::default(),
            Prefs {
                use_mode: UseMode::Background,
                cursor_overlay: true,
                live_narration: true,
                smart_bg_pointer: true,
                screen_glow: false,
            }
        );
        assert_eq!(UseMode::parse("background"), Some(UseMode::Background));
        assert_eq!(UseMode::parse("BG"), Some(UseMode::Background));
        assert_eq!(UseMode::parse("front"), Some(UseMode::Front));
        assert_eq!(UseMode::parse("Foreground"), Some(UseMode::Front));
        assert_eq!(UseMode::parse("fg"), Some(UseMode::Front));
        assert_eq!(UseMode::parse("invalid"), None);
        assert_eq!(UseMode::Background.label(), "Background Use");
        assert_eq!(UseMode::Front.label(), "Front Use");
        assert_eq!("front".parse::<UseMode>().unwrap(), UseMode::Front);
        assert!("bogus".parse::<UseMode>().is_err());
    }

    #[test]
    fn json_round_trip_and_partial_fields() {
        let p = Prefs {
            use_mode: UseMode::Front,
            cursor_overlay: false,
            live_narration: false,
            smart_bg_pointer: true,
            screen_glow: false,
        };
        let s = p.to_pretty_json();
        assert!(s.contains("\"use_mode\": \"front\""));
        assert!(s.contains("\"cursor_overlay\": false"));
        assert!(s.contains("\"live_narration\": false"));
        assert!(s.contains("\"smart_bg_pointer\": true"));
        assert!(s.contains("\"screen_glow\": false"));
        assert!(s.ends_with('\n'));
        assert_eq!(Prefs::parse_json(&s).unwrap(), p);

        // Missing fields fill safe defaults (full backward compatibility with v1 2-field prefs.json).
        assert_eq!(Prefs::parse_json("{}").unwrap(), Prefs::default());
        assert_eq!(
            Prefs::parse_json(r#"{"use_mode":"front"}"#).unwrap(),
            Prefs {
                use_mode: UseMode::Front,
                ..Prefs::default()
            }
        );
        assert_eq!(
            Prefs::parse_json(r#"{"use_mode":"front","cursor_overlay":false}"#).unwrap(),
            Prefs {
                use_mode: UseMode::Front,
                cursor_overlay: false,
                live_narration: true,
                smart_bg_pointer: true,
                screen_glow: false,
            }
        );
        assert_eq!(
            Prefs::parse_json(r#"{"cursor_overlay":false}"#).unwrap(),
            Prefs {
                cursor_overlay: false,
                ..Prefs::default()
            }
        );
        assert_eq!(
            Prefs::parse_json(r#"{"live_narration":false,"smart_bg_pointer":true}"#).unwrap(),
            Prefs {
                use_mode: UseMode::Background,
                cursor_overlay: true,
                live_narration: false,
                smart_bg_pointer: true,
                screen_glow: false,
            }
        );
        // Unknown mode fails cleanly.
        assert!(Prefs::parse_json(r#"{"use_mode":"turbo"}"#).is_err());
    }

    #[test]
    fn overlay_narration_and_bg_pointer_env_overrides() {
        assert!(resolve_cursor_overlay(true, None));
        assert!(!resolve_cursor_overlay(false, None));
        assert!(!resolve_cursor_overlay(true, Some("0")));
        assert!(!resolve_cursor_overlay(true, Some("false")));
        assert!(!resolve_cursor_overlay(true, Some("OFF")));
        assert!(resolve_cursor_overlay(false, Some("1")));
        assert!(resolve_cursor_overlay(false, Some("on")));
        // Unrecognized env falls back to persisted preference.
        assert!(resolve_cursor_overlay(true, Some("maybe")));
        assert!(!resolve_cursor_overlay(false, Some("")));

        assert!(resolve_live_narration(true, None));
        assert!(!resolve_live_narration(true, Some("off")));
        assert!(resolve_live_narration(false, Some("on")));
        assert!(!resolve_live_narration(false, Some("unknown")));

        assert!(!resolve_smart_bg_pointer(false, None));
        assert!(resolve_smart_bg_pointer(false, Some("1")));
        assert!(!resolve_smart_bg_pointer(true, Some("0")));
        assert!(resolve_smart_bg_pointer(true, Some("invalid")));

        assert!(resolve_screen_glow(true, None, None));
        assert!(!resolve_screen_glow(false, None, None));
        assert!(!resolve_screen_glow(true, Some("0"), None));
        assert!(resolve_screen_glow(false, Some("1"), None));
        assert!(!resolve_screen_glow(true, Some("1"), Some("0")));
    }

    #[test]
    fn atomic_save_load_and_corruption_fallback() {
        let path = temp_prefs_path("roundtrip");
        let dir = path.parent().unwrap().to_path_buf();

        // Missing file -> safe defaults, no error.
        let missing = load_from_path(&path);
        assert_eq!(missing.prefs, Prefs::default());
        assert!(!missing.exists);
        assert!(missing.error.is_none());

        // Atomic write creates parent dir and persists cleanly without leaving temp files.
        let want = Prefs {
            use_mode: UseMode::Front,
            cursor_overlay: false,
            live_narration: false,
            smart_bg_pointer: true,
            screen_glow: false,
        };
        save_to_path(&path, &want).unwrap();
        let loaded = load_from_path(&path);
        assert_eq!(loaded.prefs, want);
        assert!(loaded.exists);
        assert!(loaded.error.is_none());
        let leftover_tmps: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftover_tmps.is_empty(), "atomic save must not leave .tmp files");

        // Overwrite back to defaults.
        let want2 = Prefs::default();
        save_to_path(&path, &want2).unwrap();
        assert_eq!(load_from_path(&path).prefs, want2);

        // Corrupt JSON -> safe defaults with error reported.
        std::fs::write(&path, "{not valid json").unwrap();
        let bad = load_from_path(&path);
        assert_eq!(bad.prefs, Prefs::default());
        assert!(bad.exists);
        assert!(bad.error.is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
