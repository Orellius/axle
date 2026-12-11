//! Decoupled callback hook table connecting the native Menu Bar (`menubar.rs`) to optional
//! subsystems developed in parallel branches:
//! - Wave 2: Ghost Display Live PiP preview (`ghost_pip.rs`) & reactive Watchers (`watcher.rs`)
//! - Wave 3: "Watch Me" workflow recorder (`watch_me.rs`)
//!
//! Each subsystem registers its own hooks once at startup without editing `menubar.rs`, eliminating
//! cross-branch merge conflicts while providing working defaults out of the box (such as Ghost
//! Display attach/pull/destroy via `ghost_display.rs` and scanning saved recordings under
//! `axle_proto::paths::recordings_dir()`).

use std::path::{Path, PathBuf};
use std::sync::RwLock;

use axle_proto::{AppInfo, GhostDisplayCreateParams};

use crate::{apps, ghost_display, logf, policy, stream_watch};

/// Metadata for a saved workflow recording shown in `Workflows (Watch Me) ▸`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedRecordingItem {
    pub name: String,
    pub path: PathBuf,
    pub subtitle: Option<String>,
}

/// Summary of an active zero-token watcher shown in `Watchers (N active) ▸`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveWatcherItem {
    pub id: String,
    pub label: String,
}

/// Hooks for Ghost Display actions and Live PiP preview (Wave 2).
#[derive(Clone, Copy)]
pub struct GhostHooks {
    pub pip_available: fn() -> bool,
    pub is_pip_open: fn() -> bool,
    pub toggle_pip: fn(),
    pub move_app_to_ghost: fn(AppInfo) -> Result<String, String>,
    pub pull_all_to_main: fn() -> usize,
    pub destroy_all: fn() -> usize,
}

impl Default for GhostHooks {
    fn default() -> Self {
        Self {
            pip_available: default_pip_available,
            is_pip_open: default_is_pip_open,
            toggle_pip: default_toggle_pip,
            move_app_to_ghost: default_move_app_to_ghost,
            pull_all_to_main: default_pull_all_to_main,
            destroy_all: default_destroy_all_ghost,
        }
    }
}

/// Hooks for the "Watch Me" workflow recorder and saved recordings list (Wave 3).
#[derive(Clone, Copy)]
pub struct WorkflowHooks {
    pub recorder_available: fn() -> bool,
    pub is_recording: fn() -> bool,
    pub recorded_count: fn() -> usize,
    pub start_recording: fn() -> Result<(), String>,
    pub stop_and_save: fn() -> Result<String, String>,
    pub cancel_recording: fn(),
    pub list_recordings: fn() -> Vec<SavedRecordingItem>,
    pub recordings_dir: fn() -> PathBuf,
}

impl Default for WorkflowHooks {
    fn default() -> Self {
        Self {
            recorder_available: default_recorder_available,
            is_recording: default_is_recording,
            recorded_count: default_recorded_count,
            start_recording: default_start_recording,
            stop_and_save: default_stop_and_save,
            cancel_recording: default_cancel_recording,
            list_recordings: default_list_recordings,
            recordings_dir: axle_proto::paths::recordings_dir,
        }
    }
}

/// Hooks for reactive zero-token watchers (Wave 2).
#[derive(Clone, Copy)]
pub struct WatcherHooks {
    pub active_watchers: fn() -> Vec<ActiveWatcherItem>,
    pub active_count: fn() -> usize,
    pub cancel_all: fn() -> usize,
}

impl Default for WatcherHooks {
    fn default() -> Self {
        Self {
            active_watchers: default_active_watchers,
            active_count: default_active_watcher_count,
            cancel_all: default_cancel_all_watchers,
        }
    }
}

/// Combined hook table (instantiable independently for headless unit tests).
#[derive(Clone, Copy, Default)]
pub struct HookTable {
    pub ghost: GhostHooks,
    pub workflow: WorkflowHooks,
    pub watcher: WatcherHooks,
}

static HOOKS: RwLock<HookTable> = RwLock::new(HookTable {
    ghost: GhostHooks {
        pip_available: default_pip_available,
        is_pip_open: default_is_pip_open,
        toggle_pip: default_toggle_pip,
        move_app_to_ghost: default_move_app_to_ghost,
        pull_all_to_main: default_pull_all_to_main,
        destroy_all: default_destroy_all_ghost,
    },
    workflow: WorkflowHooks {
        recorder_available: default_recorder_available,
        is_recording: default_is_recording,
        recorded_count: default_recorded_count,
        start_recording: default_start_recording,
        stop_and_save: default_stop_and_save,
        cancel_recording: default_cancel_recording,
        list_recordings: default_list_recordings,
        recordings_dir: axle_proto::paths::recordings_dir,
    },
    watcher: WatcherHooks {
        active_watchers: default_active_watchers,
        active_count: default_active_watcher_count,
        cancel_all: default_cancel_all_watchers,
    },
});

// ---------- Registration entrypoints (called at startup by Wave 2 / Wave 3 modules) ----------

pub fn register_ghost_hooks(ghost: GhostHooks) {
    HOOKS.write().unwrap_or_else(|e| e.into_inner()).ghost = ghost;
}

pub fn register_workflow_hooks(workflow: WorkflowHooks) {
    HOOKS.write().unwrap_or_else(|e| e.into_inner()).workflow = workflow;
}

pub fn register_watcher_hooks(watcher: WatcherHooks) {
    HOOKS.write().unwrap_or_else(|e| e.into_inner()).watcher = watcher;
}

fn snapshot() -> HookTable {
    *HOOKS.read().unwrap_or_else(|e| e.into_inner())
}

// ---------- Dispatch helpers called by menubar.rs ----------

pub fn pip_available() -> bool {
    (snapshot().ghost.pip_available)()
}

pub fn is_pip_open() -> bool {
    (snapshot().ghost.is_pip_open)()
}

pub fn toggle_pip() {
    (snapshot().ghost.toggle_pip)();
}

pub fn move_app_to_ghost(app: AppInfo) -> Result<String, String> {
    (snapshot().ghost.move_app_to_ghost)(app)
}

pub fn pull_all_to_main() -> usize {
    (snapshot().ghost.pull_all_to_main)()
}

pub fn destroy_all_ghost() -> usize {
    (snapshot().ghost.destroy_all)()
}

pub fn recorder_available() -> bool {
    (snapshot().workflow.recorder_available)()
}

pub fn is_recording() -> bool {
    (snapshot().workflow.is_recording)()
}

pub fn recorded_count() -> usize {
    (snapshot().workflow.recorded_count)()
}

pub fn start_recording() -> Result<(), String> {
    (snapshot().workflow.start_recording)()
}

pub fn stop_and_save_recording() -> Result<String, String> {
    (snapshot().workflow.stop_and_save)()
}

pub fn cancel_recording() {
    (snapshot().workflow.cancel_recording)();
}

pub fn list_recordings() -> Vec<SavedRecordingItem> {
    (snapshot().workflow.list_recordings)()
}

pub fn recordings_dir() -> PathBuf {
    (snapshot().workflow.recordings_dir)()
}

pub fn active_watchers() -> Vec<ActiveWatcherItem> {
    (snapshot().watcher.active_watchers)()
}

pub fn active_watcher_count() -> usize {
    (snapshot().watcher.active_count)()
}

pub fn cancel_all_watchers() -> usize {
    (snapshot().watcher.cancel_all)()
}

// ---------- Default built-in implementations ----------

fn default_pip_available() -> bool {
    false
}

fn default_is_pip_open() -> bool {
    false
}

fn default_toggle_pip() {
    logf!("menubar_hooks: Ghost PiP preview is not registered in this build");
}

fn default_move_app_to_ghost(app: AppInfo) -> Result<String, String> {
    let (mode, why) = policy::decide(&app);
    if mode < policy::Mode::Click {
        return Err(format!(
            "{} is in {} mode ({why}); moving to Ghost Display needs at least click mode",
            app.name,
            mode.as_str()
        ));
    }
    let wins = apps::window_list(false);
    let Some(win) = wins
        .into_iter()
        .find(|w| w.pid == app.pid && w.layer == 0 && w.frame.w >= 40.0 && w.frame.h >= 40.0)
    else {
        return Err(format!(
            "{} has no standard window to move to Ghost Display",
            app.name
        ));
    };
    let (displays, _) = ghost_display::active_summary();
    let target_did = if displays == 0 {
        let created =
            ghost_display::create(&GhostDisplayCreateParams::default()).map_err(|e| e.to_string())?;
        Some(created.display_id)
    } else {
        ghost_display::status().displays.first().map(|d| d.display_id)
    };
    let res = ghost_display::attach_window(app.pid, win.id, app.name.clone(), win.frame, target_did)
        .map_err(|e| e.to_string())?;
    Ok(format!(
        "moved {} window {} to Ghost Display {}",
        app.name, res.attached.window_id, res.display.display_id
    ))
}

fn default_pull_all_to_main() -> usize {
    let res = ghost_display::detach_all();
    let n = res.restored.len();
    if n > 0 {
        logf!("menubar: pulled {n} window(s) from Ghost Display to main");
    }
    n
}

fn default_destroy_all_ghost() -> usize {
    match ghost_display::destroy(None, true) {
        Ok(res) => {
            let n = res.destroyed_displays.len();
            logf!(
                "menubar: destroyed {} Ghost Display(s) (restored {} window(s))",
                n,
                res.restored_windows.len()
            );
            n
        }
        Err(e) => {
            logf!("menubar: destroy Ghost Display failed: {e}");
            0
        }
    }
}

fn default_recorder_available() -> bool {
    false
}

fn default_is_recording() -> bool {
    false
}

fn default_recorded_count() -> usize {
    0
}

fn default_start_recording() -> Result<(), String> {
    Err("Watch Me workflow recorder is not registered in this build".into())
}

fn default_stop_and_save() -> Result<String, String> {
    Err("Watch Me workflow recorder is not registered in this build".into())
}

fn default_cancel_recording() {}

fn default_list_recordings() -> Vec<SavedRecordingItem> {
    scan_recordings_dir(&axle_proto::paths::recordings_dir())
}

/// Scan `dir` for saved recording directories containing `replay.js`, `SKILL.md`, or
/// `recording.json`, sorted alphabetically by name (capped at 20).
pub(crate) fn scan_recordings_dir(dir: &Path) -> Vec<SavedRecordingItem> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut items = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let has_replay = path.join("replay.js").exists();
        let has_skill = path.join("SKILL.md").exists();
        let has_json = path.join("recording.json").exists();
        if !(has_replay || has_skill || has_json) {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()).map(str::to_string) else {
            continue;
        };
        let subtitle = if has_skill && has_replay {
            Some("skill + replay".into())
        } else if has_replay {
            Some("replay.js".into())
        } else {
            Some("recording".into())
        };
        items.push(SavedRecordingItem { name, path, subtitle });
    }
    items.sort_by_key(|a| a.name.to_lowercase());
    items.truncate(20);
    items
}

fn default_active_watchers() -> Vec<ActiveWatcherItem> {
    Vec::new()
}

fn default_active_watcher_count() -> usize {
    0
}

fn default_cancel_all_watchers() -> usize {
    stream_watch::stop_all();
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static MOCK_PIP_OPEN: AtomicBool = AtomicBool::new(false);
    static MOCK_RECORDING: AtomicBool = AtomicBool::new(false);
    static MOCK_WATCHERS_CANCELLED: AtomicUsize = AtomicUsize::new(0);

    fn mock_pip_avail() -> bool {
        true
    }
    fn mock_pip_open() -> bool {
        MOCK_PIP_OPEN.load(Ordering::SeqCst)
    }
    fn mock_pip_toggle() {
        let prev = MOCK_PIP_OPEN.load(Ordering::SeqCst);
        MOCK_PIP_OPEN.store(!prev, Ordering::SeqCst);
    }
    fn mock_move_app(app: AppInfo) -> Result<String, String> {
        Ok(format!("moved {}", app.name))
    }
    fn mock_pull() -> usize {
        2
    }
    fn mock_destroy() -> usize {
        1
    }

    fn mock_rec_avail() -> bool {
        true
    }
    fn mock_is_rec() -> bool {
        MOCK_RECORDING.load(Ordering::SeqCst)
    }
    fn mock_rec_count() -> usize {
        if MOCK_RECORDING.load(Ordering::SeqCst) {
            3
        } else {
            0
        }
    }
    fn mock_rec_start() -> Result<(), String> {
        MOCK_RECORDING.store(true, Ordering::SeqCst);
        Ok(())
    }
    fn mock_rec_stop() -> Result<String, String> {
        MOCK_RECORDING.store(false, Ordering::SeqCst);
        Ok("demo-skill".into())
    }
    fn mock_rec_cancel() {
        MOCK_RECORDING.store(false, Ordering::SeqCst);
    }

    fn mock_active_watchers() -> Vec<ActiveWatcherItem> {
        vec![ActiveWatcherItem {
            id: "w1".into(),
            label: "Waiting for \"Done\" in Xcode".into(),
        }]
    }
    fn mock_active_watcher_count() -> usize {
        1
    }
    fn mock_cancel_watchers() -> usize {
        MOCK_WATCHERS_CANCELLED.fetch_add(1, Ordering::SeqCst);
        1
    }

    #[test]
    fn hook_table_defaults_and_custom_registration_work_cleanly() {
        let def = HookTable::default();
        assert!(!(def.ghost.pip_available)());
        assert!(!(def.ghost.is_pip_open)());
        assert!(!(def.workflow.recorder_available)());
        assert!(!(def.workflow.is_recording)());
        assert_eq!((def.workflow.recorded_count)(), 0);
        assert!((def.workflow.start_recording)().is_err());
        assert!((def.watcher.active_watchers)().is_empty());
        assert_eq!((def.watcher.active_count)(), 0);

        let custom = HookTable {
            ghost: GhostHooks {
                pip_available: mock_pip_avail,
                is_pip_open: mock_pip_open,
                toggle_pip: mock_pip_toggle,
                move_app_to_ghost: mock_move_app,
                pull_all_to_main: mock_pull,
                destroy_all: mock_destroy,
            },
            workflow: WorkflowHooks {
                recorder_available: mock_rec_avail,
                is_recording: mock_is_rec,
                recorded_count: mock_rec_count,
                start_recording: mock_rec_start,
                stop_and_save: mock_rec_stop,
                cancel_recording: mock_rec_cancel,
                list_recordings: default_list_recordings,
                recordings_dir: axle_proto::paths::recordings_dir,
            },
            watcher: WatcherHooks {
                active_watchers: mock_active_watchers,
                active_count: mock_active_watcher_count,
                cancel_all: mock_cancel_watchers,
            },
        };

        assert!((custom.ghost.pip_available)());
        MOCK_PIP_OPEN.store(false, Ordering::SeqCst);
        (custom.ghost.toggle_pip)();
        assert!((custom.ghost.is_pip_open)());
        assert_eq!(
            (custom.ghost.move_app_to_ghost)(AppInfo {
                name: "TextEdit".into(),
                pid: 1,
                bundle_id: None
            })
            .unwrap(),
            "moved TextEdit"
        );
        assert_eq!((custom.ghost.pull_all_to_main)(), 2);
        assert_eq!((custom.ghost.destroy_all)(), 1);

        assert!((custom.workflow.recorder_available)());
        (custom.workflow.start_recording)().unwrap();
        assert!((custom.workflow.is_recording)());
        assert_eq!((custom.workflow.recorded_count)(), 3);
        assert_eq!((custom.workflow.stop_and_save)().unwrap(), "demo-skill");
        assert!(!(custom.workflow.is_recording)());

        let ws = (custom.watcher.active_watchers)();
        assert_eq!(ws.len(), 1);
        assert_eq!((custom.watcher.active_count)(), 1);
        assert_eq!(ws[0].id, "w1");
        assert_eq!((custom.watcher.cancel_all)(), 1);
        assert!(MOCK_WATCHERS_CANCELLED.load(Ordering::SeqCst) >= 1);
    }

    #[test]
    fn scan_recordings_dir_finds_saved_skills_and_ignores_unrelated_dirs() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("axle-rec-scan-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(root.join("zebra-flow")).unwrap();
        std::fs::write(root.join("zebra-flow/replay.js"), "// replay").unwrap();
        std::fs::write(root.join("zebra-flow/SKILL.md"), "# skill").unwrap();

        std::fs::create_dir_all(root.join("alpha-flow")).unwrap();
        std::fs::write(root.join("alpha-flow/replay.js"), "// replay").unwrap();

        std::fs::create_dir_all(root.join("empty-junk")).unwrap();
        std::fs::write(root.join("stray-file.txt"), "hi").unwrap();

        let items = scan_recordings_dir(&root);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].name, "alpha-flow");
        assert_eq!(items[0].subtitle.as_deref(), Some("replay.js"));
        assert_eq!(items[1].name, "zebra-flow");
        assert_eq!(items[1].subtitle.as_deref(), Some("skill + replay"));

        let _ = std::fs::remove_dir_all(&root);
    }
}
