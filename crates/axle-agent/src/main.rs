//! `Axle.app/Contents/MacOS/axle-agent`: the grant holder. Started by the LaunchAgent
//! (`serve`, the default) or through LaunchServices for the one-time grant prompts.
//!
//! The main thread runs `NSApplication` (accessory: `LSUIElement`, no Dock icon) so the agent
//! can show its own windows (the overlay while acting, the grant prompt); socket work runs on
//! worker threads.

mod act;
mod apps;
mod ax;
mod bg_input;
mod capture;
mod clip;
mod drawn;
mod ffi_cg;
mod ghost_display;
mod ghost_pip;
mod incremental_ocr;
mod input;
mod log;
mod menu;
mod menubar;
mod menubar_hooks;
mod observe;
mod overlay;
mod peer_auth;
mod policy;
mod prefs;
mod prompt;
mod server;
mod shutdown;
mod stop;
mod stream_watch;
mod ui;
mod watch_me;
mod watcher;

use objc2::msg_send;
use objc2::runtime::AnyObject;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Connect to the WindowServer first (ScreenCaptureKit aborts with CGS_REQUIRE_INIT otherwise).
    ax::connect_window_server();
    match args.first().map(String::as_str).unwrap_or("serve") {
        "serve" => serve(),
        "grants" => println!("{}", serde_json::to_string(&ax::grants()).unwrap()),
        "request-grants" => {
            let g = ax::request_grants();
            logf!(
                "request-grants: accessibility={} screen_recording={}",
                g.accessibility,
                g.screen_recording
            );
        }
        "--version" => println!("axle-agent {}", env!("CARGO_PKG_VERSION")),
        other => {
            eprintln!("usage: axle-agent [serve|grants|request-grants|--version] (got {other:?})");
            std::process::exit(2);
        }
    }
}

fn serve() {
    let path = axle_proto::paths::socket();
    let g = ax::grants();
    logf!(
        "agent {} starting: exe={} socket={} accessibility={} screen_recording={}",
        env!("CARGO_PKG_VERSION"),
        std::env::current_exe()
            .map(|p| p.display().to_string())
            .unwrap_or_default(),
        path.display(),
        g.accessibility,
        g.screen_recording
    );
    // Install SIGTERM/SIGINT handlers BEFORE the bind-wait loop so a LaunchAgent waiting behind
    // a hand-started agent still exits 0 cleanly on `axle quit` instead of dying to uncaught
    // SIGTERM and immediately respawning under KeepAlive: { SuccessfulExit: false }.
    shutdown::install_signal_handlers();
    // If another agent (one started by hand with `open`) holds the socket, wait for it to go
    // away and take over, instead of exiting: launchd does not restart a clean exit.
    let mut waiting = false;
    let listener = loop {
        if shutdown::is_shutting_down() {
            std::thread::sleep(std::time::Duration::from_millis(200));
            continue;
        }
        match server::bind(&path) {
            Ok(l) => break l,
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                if !waiting {
                    logf!("another agent serves {}; waiting to take over", path.display());
                    waiting = true;
                }
                std::thread::sleep(std::time::Duration::from_secs(3));
            }
            Err(e) => {
                logf!("cannot bind {}: {e}", path.display());
                std::process::exit(1);
            }
        }
    };
    if waiting {
        logf!("took over {}", path.display());
    }
    // Only mark the socket owned AFTER bind succeeds so a waiting agent never unlinks the
    // active agent's socket.
    shutdown::mark_socket_owned(path.clone());
    // Start the session event tap first so recovery events from `release_recorded()` are tagged
    // and observed after the idle tracker is seeded.
    stop::ensure_tap();
    // A previous agent that died mid-hold: release exactly what it recorded holding.
    stop::release_recorded();
    // Synchronize the in-process S9b preference mirror and register real Ghost PiP, Watcher,
    // and Watch Me subsystem hooks before mounting the Menu Bar status item.
    bg_input::set_smart_bg_pointer_pref(prefs::get().smart_bg_pointer);
    register_menubar_hooks();
    std::thread::spawn(move || server::serve(listener));
    unsafe {
        let app: *mut AnyObject = msg_send![ax::class(c"NSApplication"), sharedApplication];
        // Accessory: may show windows and a Menu Bar status item, never takes a Dock icon.
        let _: bool = msg_send![app, setActivationPolicy: 1isize];
        menubar::install_on_main();
        let _: () = msg_send![app, run];
    }
}

fn hook_pip_available() -> bool {
    true
}

fn hook_toggle_pip() {
    let _ = ghost_pip::toggle();
    menubar::refresh_status();
}

fn hook_move_app_to_ghost(app: axle_proto::AppInfo) -> Result<String, String> {
    let res = ghost_display::attach_app_front_window(app.pid).map_err(|e| e.to_string())?;
    menubar::refresh_status();
    Ok(format!(
        "moved {} window {} to Ghost Display {}",
        app.name, res.attached.window_id, res.display.display_id
    ))
}

fn hook_pull_all_to_main() -> usize {
    let n = ghost_display::pull_all_to_main().restored.len();
    menubar::refresh_status();
    n
}

fn hook_destroy_all_ghost() -> usize {
    let n = match ghost_display::destroy(None, true) {
        Ok(res) => {
            let count = res.destroyed_displays.len();
            logf!(
                "menubar: destroyed {} Ghost Display(s) (restored {} window(s))",
                count,
                res.restored_windows.len()
            );
            count
        }
        Err(e) => {
            logf!("menubar: destroy Ghost Display failed: {e}");
            0
        }
    };
    menubar::refresh_status();
    n
}

fn hook_active_watchers() -> Vec<menubar_hooks::ActiveWatcherItem> {
    watcher::active_watchers()
        .into_iter()
        .map(|w| menubar_hooks::ActiveWatcherItem {
            id: w.id.to_string(),
            label: w.format_menu_line(),
        })
        .collect()
}

fn hook_cancel_all_watchers() -> usize {
    let n = watcher::cancel_all();
    menubar::refresh_status();
    n
}

fn hook_recorder_available() -> bool {
    true
}

fn hook_start_recording() -> Result<(), String> {
    watch_me::start()?;
    menubar::refresh_status();
    Ok(())
}

fn hook_stop_and_save() -> Result<String, String> {
    let res = watch_me::stop_and_save(None).map(|saved| saved.name);
    menubar::refresh_status();
    res
}

fn hook_cancel_recording() {
    watch_me::cancel();
    menubar::refresh_status();
}

fn saved_workflow_meta_to_menu_item(
    meta: watch_me::SavedWorkflowMeta,
) -> menubar_hooks::SavedRecordingItem {
    let subtitle = if !meta.app.is_empty() && meta.step_count > 0 {
        let app = axle_core::serialize::clip(&meta.app, 18);
        Some(format!(
            "{app} · {} step{}",
            meta.step_count,
            if meta.step_count == 1 { "" } else { "s" }
        ))
    } else if meta.step_count > 0 {
        Some(format!(
            "{} step{}",
            meta.step_count,
            if meta.step_count == 1 { "" } else { "s" }
        ))
    } else if meta.has_skill_md && meta.has_replay_js {
        Some("skill + replay".into())
    } else if meta.has_replay_js {
        Some("replay.js".into())
    } else {
        Some("recording".into())
    };
    menubar_hooks::SavedRecordingItem {
        name: meta.name,
        path: meta.dir,
        subtitle,
    }
}

fn hook_list_recordings() -> Vec<menubar_hooks::SavedRecordingItem> {
    watch_me::list_saved_recordings()
        .into_iter()
        .take(20)
        .map(saved_workflow_meta_to_menu_item)
        .collect()
}

/// Wire real Ghost PiP, Ghost Display, Reactive Watcher, and Watch Me implementations into
/// `menubar_hooks` at agent startup (before `menubar::install_on_main()`).
pub(crate) fn register_menubar_hooks() {
    menubar_hooks::register_ghost_hooks(menubar_hooks::GhostHooks {
        pip_available: hook_pip_available,
        is_pip_open: ghost_pip::is_open,
        toggle_pip: hook_toggle_pip,
        move_app_to_ghost: hook_move_app_to_ghost,
        pull_all_to_main: hook_pull_all_to_main,
        destroy_all: hook_destroy_all_ghost,
    });
    menubar_hooks::register_watcher_hooks(menubar_hooks::WatcherHooks {
        active_watchers: hook_active_watchers,
        active_count: watcher::active_count,
        cancel_all: hook_cancel_all_watchers,
    });
    menubar_hooks::register_workflow_hooks(menubar_hooks::WorkflowHooks {
        recorder_available: hook_recorder_available,
        is_recording: watch_me::is_recording,
        recorded_count: watch_me::recorded_count,
        start_recording: hook_start_recording,
        stop_and_save: hook_stop_and_save,
        cancel_recording: hook_cancel_recording,
        list_recordings: hook_list_recordings,
        recordings_dir: watch_me::recordings_dir,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn register_menubar_hooks_wires_real_subsystems_cleanly() {
        register_menubar_hooks();

        // Ghost Display + PiP hooks are live without creating any panel or display.
        assert!(menubar_hooks::pip_available());
        assert!(!menubar_hooks::is_pip_open());
        // Self-PID is refused by ghost_display::attach_app_front_window (proving the real hook is wired).
        let own = axle_proto::AppInfo {
            name: "Axle".into(),
            pid: std::process::id() as i32,
            bundle_id: Some("com.orellius.axle.agent".into()),
        };
        let err = menubar_hooks::move_app_to_ghost(own).unwrap_err();
        assert!(err.contains("refused"), "expected self-pid refusal, got: {err}");

        // Reactive Watcher hooks are wired to watcher.rs (read-only assertions so concurrent
        // watcher unit tests in the same binary are never disrupted).
        let _count = menubar_hooks::active_watcher_count();
        let _items = menubar_hooks::active_watchers();

        // Watch Me workflow hooks are wired to watch_me.rs.
        assert!(menubar_hooks::recorder_available());
        assert!(!menubar_hooks::is_recording());
        assert_eq!(menubar_hooks::recorded_count(), 0);
        assert_eq!(menubar_hooks::recordings_dir(), watch_me::recordings_dir());
        // Stopping when not recording surfaces watch_me's real error (not default unregistered stub).
        let stop_err = menubar_hooks::stop_and_save_recording().unwrap_err();
        assert!(
            stop_err.contains("no Watch Me recording is active"),
            "unexpected stop_and_save error: {stop_err}"
        );
    }

    #[test]
    fn saved_workflow_meta_formats_subtitles_cleanly() {
        let item = saved_workflow_meta_to_menu_item(watch_me::SavedWorkflowMeta {
            name: "watch-notes-123".into(),
            dir: PathBuf::from("/tmp/watch-notes-123"),
            app: "Notes".into(),
            description: "Demo".into(),
            step_count: 4,
            param_count: 1,
            has_replay_js: true,
            has_skill_md: true,
            source: "watch_me".into(),
        });
        assert_eq!(item.name, "watch-notes-123");
        assert_eq!(item.subtitle.as_deref(), Some("Notes · 4 steps"));

        let legacy = saved_workflow_meta_to_menu_item(watch_me::SavedWorkflowMeta {
            name: "legacy-flow".into(),
            dir: PathBuf::from("/tmp/legacy-flow"),
            app: String::new(),
            description: String::new(),
            step_count: 0,
            param_count: 0,
            has_replay_js: true,
            has_skill_md: true,
            source: "mcp_record".into(),
        });
        assert_eq!(legacy.subtitle.as_deref(), Some("skill + replay"));
    }
}
