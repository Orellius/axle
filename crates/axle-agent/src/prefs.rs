//! Agent-side cached reader & Menu Bar writer for `prefs.json`.
//!
//! Strictly separate from `policy.json` (which only `prompt.rs` may write). No RPC method in
//! `server.rs` or MCP tool in `axle-mcp` ever calls `set_use_mode`, `set_cursor_overlay`, or
//! `update`; only direct user clicks in `menubar.rs` (or local `axle` CLI invocations) write
//! `prefs.json`.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use axle_core::prefs::{
    load_from_path, resolve_cursor_overlay, resolve_live_narration, resolve_screen_glow,
    resolve_smart_bg_pointer, save_to_path,
};
pub use axle_core::prefs::{Prefs, UseMode};

use crate::logf;

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileStamp {
    mtime: Option<SystemTime>,
    len: u64,
    ino: u64,
}

fn stamp_of(path: &Path) -> Option<FileStamp> {
    let m = std::fs::metadata(path).ok()?;
    Some(FileStamp {
        mtime: m.modified().ok(),
        len: m.len(),
        ino: m.ino(),
    })
}

struct CacheEntry {
    path: PathBuf,
    stamp: Option<FileStamp>,
    prefs: Prefs,
}

/// Mtime + size + inode cached store for `prefs.json`.
///
/// Tracking `ino` alongside `mtime` and `len` guarantees that atomic temp+rename updates from
/// the `axle` CLI take effect immediately even if two writes land within the same clock tick.
pub struct PrefsStore {
    cache: Mutex<Option<CacheEntry>>,
}

impl PrefsStore {
    pub const fn new() -> Self {
        Self {
            cache: Mutex::new(None),
        }
    }

    pub fn load(&self, path: &Path) -> Prefs {
        let stamp = stamp_of(path);
        let mut g = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = g.as_ref() {
            if c.path == path && c.stamp == stamp {
                return c.prefs;
            }
        }
        let loaded = load_from_path(path);
        if let Some(err) = &loaded.error {
            logf!(
                "prefs: {} is malformed ({err}); falling back to defaults (background, overlay=on)",
                path.display()
            );
        }
        *g = Some(CacheEntry {
            path: path.to_path_buf(),
            stamp,
            prefs: loaded.prefs,
        });
        loaded.prefs
    }

    pub fn save(&self, path: &Path, prefs: Prefs) -> Result<Prefs, String> {
        save_to_path(path, &prefs)?;
        let stamp = stamp_of(path);
        let mut g = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        *g = Some(CacheEntry {
            path: path.to_path_buf(),
            stamp,
            prefs,
        });
        Ok(prefs)
    }

    pub fn update(&self, path: &Path, f: impl FnOnce(&mut Prefs)) -> Result<Prefs, String> {
        let mut prefs = self.load(path);
        f(&mut prefs);
        self.save(path, prefs)
    }
}

static STORE: PrefsStore = PrefsStore::new();

pub fn path() -> PathBuf {
    axle_proto::paths::prefs()
}

/// Current persisted user preferences (mtime/inode-cached; safe defaults if absent/malformed).
/// Keeps `bg_input::SMART_BG_POINTER_PREF` synchronized so CLI `axle bg-pointer on/off` takes
/// effect immediately without restarting `axle-agent`.
pub fn get() -> Prefs {
    let p = path();
    let prefs = STORE.load(&p);
    crate::bg_input::set_smart_bg_pointer_pref(prefs.smart_bg_pointer);
    prefs
}

/// Active interaction mode (`UseMode::Background` default, or `UseMode::Front`).
pub fn use_mode() -> UseMode {
    get().use_mode
}

/// Active immutable Host `ExecutionPolicy` (`StrictBackground` by default when `UseMode::Background`).
pub fn execution_policy() -> axle_core::execution::ExecutionPolicy {
    let env_override = std::env::var("AXLE_EXECUTION_POLICY").ok();
    axle_core::execution::ExecutionPolicy::resolve_host_default(use_mode(), env_override.as_deref())
}

/// Whether `BackgroundBackend::ExperimentalSkyLight` (`WindowKeyScope` / `SLPSPostEventRecordTo`
/// `0xf8` + `SLSSigningKey`) is explicitly opted in via `AXLE_EXPERIMENTAL_SKYLIGHT=1`.
/// Disabled by default and always forbidden under `ExecutionPolicy::StrictBackground`.
pub fn experimental_skylight_enabled() -> bool {
    std::env::var("AXLE_EXPERIMENTAL_SKYLIGHT")
        .ok()
        .and_then(|v| axle_core::prefs::parse_toggle(&v))
        .unwrap_or(false)
}

/// Effective cursor overlay visibility (`prefs.cursor_overlay`, overridden by `AXLE_OVERLAY`).
pub fn cursor_overlay() -> bool {
    let env_val = std::env::var("AXLE_OVERLAY").ok();
    resolve_cursor_overlay(get().cursor_overlay, env_val.as_deref())
}

/// Effective live step narration visibility (`prefs.live_narration`, overridden by `AXLE_NARRATION`).
pub fn live_narration() -> bool {
    let env_val = std::env::var("AXLE_NARRATION").ok();
    resolve_live_narration(get().live_narration, env_val.as_deref())
}

/// Effective Smart Background Pointer (S9b) toggle (`prefs.smart_bg_pointer`, overridden by
/// `AXLE_BG_POINTER`).
pub fn smart_bg_pointer() -> bool {
    let env_val = std::env::var("AXLE_BG_POINTER").ok();
    resolve_smart_bg_pointer(get().smart_bg_pointer, env_val.as_deref())
}

/// Effective Screen Edge Glow visibility (`prefs.screen_glow`, overridden by `AXLE_SCREEN_GLOW`
/// or `AXLE_OVERLAY=0`).
#[allow(dead_code)]
pub fn screen_glow() -> bool {
    let env_val = std::env::var("AXLE_SCREEN_GLOW").ok();
    let overlay_val = std::env::var("AXLE_OVERLAY").ok();
    resolve_screen_glow(get().screen_glow, env_val.as_deref(), overlay_val.as_deref())
}

/// Persist `use_mode` (called ONLY from user Menu Bar clicks).
pub fn set_use_mode(mode: UseMode) -> Result<Prefs, String> {
    let p = path();
    let updated = STORE.update(&p, |prefs| prefs.use_mode = mode)?;
    logf!(
        "prefs: use_mode set to {} ({})",
        updated.use_mode.as_str(),
        p.display()
    );
    Ok(updated)
}

/// Persist `cursor_overlay` (called ONLY from user Menu Bar clicks).
#[allow(dead_code)]
pub fn set_cursor_overlay(enabled: bool) -> Result<Prefs, String> {
    let p = path();
    let updated = STORE.update(&p, |prefs| prefs.cursor_overlay = enabled)?;
    logf!(
        "prefs: cursor_overlay set to {} ({})",
        updated.cursor_overlay,
        p.display()
    );
    Ok(updated)
}

/// Persist `live_narration` (called ONLY from user Menu Bar clicks).
#[allow(dead_code)]
pub fn set_live_narration(enabled: bool) -> Result<Prefs, String> {
    let p = path();
    let updated = STORE.update(&p, |prefs| prefs.live_narration = enabled)?;
    logf!(
        "prefs: live_narration set to {} ({})",
        updated.live_narration,
        p.display()
    );
    Ok(updated)
}

/// Persist both `cursor_overlay` and `live_narration` together (called ONLY from the Menu Bar's
/// `"Show Cursor & Live Narration"` toggle).
pub fn set_cursor_and_narration(enabled: bool) -> Result<Prefs, String> {
    let p = path();
    let updated = STORE.update(&p, |prefs| {
        prefs.cursor_overlay = enabled;
        prefs.live_narration = enabled;
    })?;
    logf!(
        "prefs: cursor_overlay={} live_narration={} ({})",
        updated.cursor_overlay,
        updated.live_narration,
        p.display()
    );
    Ok(updated)
}

/// Persist `screen_glow` (called ONLY from user Menu Bar clicks).
pub fn set_screen_glow(enabled: bool) -> Result<Prefs, String> {
    let p = path();
    let updated = STORE.update(&p, |prefs| prefs.screen_glow = enabled)?;
    logf!("prefs: screen_glow={} ({})", updated.screen_glow, p.display());
    Ok(updated)
}

/// Persist `smart_bg_pointer` (called ONLY from user Menu Bar clicks).
pub fn set_smart_bg_pointer(enabled: bool) -> Result<Prefs, String> {
    let p = path();
    let updated = STORE.update(&p, |prefs| prefs.smart_bg_pointer = enabled)?;
    crate::bg_input::set_smart_bg_pointer_pref(updated.smart_bg_pointer);
    logf!(
        "prefs: smart_bg_pointer set to {} ({})",
        updated.smart_bg_pointer,
        p.display()
    );
    Ok(updated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::UNIX_EPOCH;

    fn temp_path(tag: &str) -> PathBuf {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        std::env::temp_dir()
            .join(format!("axle-agent-prefs-{}-{}-{nanos}", std::process::id(), tag))
            .join("prefs.json")
    }

    #[test]
    fn store_reloads_immediately_after_external_atomic_write() {
        let path = temp_path("reload");
        let dir = path.parent().unwrap().to_path_buf();
        let store = PrefsStore::new();

        // Missing file -> default Background + overlay on.
        assert_eq!(store.load(&path), Prefs::default());

        // External atomic write (simulating `axle mode front` from CLI).
        let ext = Prefs {
            use_mode: UseMode::Front,
            cursor_overlay: false,
            live_narration: false,
            smart_bg_pointer: true,
            screen_glow: false,
        };
        save_to_path(&path, &ext).unwrap();
        assert_eq!(store.load(&path), ext);

        // External write back to Background within the same tick (new inode from rename).
        let ext2 = Prefs::default();
        save_to_path(&path, &ext2).unwrap();
        assert_eq!(store.load(&path), ext2);

        // Corrupt write -> safe defaults.
        std::fs::write(&path, "not-json").unwrap();
        assert_eq!(store.load(&path), Prefs::default());

        // Store update recovers and writes clean JSON.
        let saved = store
            .update(&path, |p| {
                p.use_mode = UseMode::Front;
                p.smart_bg_pointer = true;
            })
            .unwrap();
        assert_eq!(
            saved,
            Prefs {
                use_mode: UseMode::Front,
                cursor_overlay: true,
                live_narration: true,
                smart_bg_pointer: true,
                screen_glow: false,
            }
        );
        assert_eq!(load_from_path(&path).prefs, saved);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn store_handles_switching_paths_without_stale_cache() {
        let p1 = temp_path("p1");
        let p2 = temp_path("p2");
        let store = PrefsStore::new();

        save_to_path(
            &p1,
            &Prefs {
                use_mode: UseMode::Front,
                cursor_overlay: false,
                ..Prefs::default()
            },
        )
        .unwrap();
        save_to_path(&p2, &Prefs::default()).unwrap();

        assert_eq!(store.load(&p1).use_mode, UseMode::Front);
        assert_eq!(store.load(&p2).use_mode, UseMode::Background);

        let _ = std::fs::remove_dir_all(p1.parent().unwrap());
        let _ = std::fs::remove_dir_all(p2.parent().unwrap());
    }
}
