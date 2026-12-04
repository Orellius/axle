//! Unix socket server: one thread per connection, one JSON-RPC request per line.

use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::time::{Duration, Instant};

use axle_core::Rect;
use axle_proto::{
    codes, ghost_codes, ghost_method, method, write_line, ActParams, AppInfo, CaptureParams, CaptureResult, GhostDisplayAttachParams, GhostDisplayCreateParams, GhostDisplayDestroyParams,
    GhostDisplayDetachParams, Hello, OcrParams, OcrResult, OpenParams, Request, Response, RpcError, SettleParams, TreeParams, WindowInfo, PROTOCOL_VERSION,
};
use serde::Serialize;
use serde_json::Value;

use crate::ax::{self, AxFail};
use crate::{act, apps, capture, drawn, ghost_display, incremental_ocr, logf, observe, policy, stream_watch};

/// Bind the socket, owner-only. Refuses if another agent already answers on it.
pub fn bind(path: &Path) -> std::io::Result<UnixListener> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    if path.exists() {
        if UnixStream::connect(path).is_ok() {
            return Err(std::io::Error::new(std::io::ErrorKind::AddrInUse, "another axle agent is serving this socket"));
        }
        std::fs::remove_file(path)?;
    }
    let l = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(l)
}

pub fn serve(listener: UnixListener) {
    for conn in listener.incoming() {
        match conn {
            Ok(s) => {
                std::thread::spawn(move || handle_conn(s));
            }
            Err(e) => logf!("accept failed: {e}"),
        }
    }
}

fn peer_uid(s: &UnixStream) -> Option<u32> {
    let (mut uid, mut gid) = (0u32, 0u32);
    let r = unsafe { libc::getpeereid(s.as_raw_fd(), &mut uid, &mut gid) };
    (r == 0).then_some(uid)
}

fn handle_conn(s: UnixStream) {
    let me = unsafe { libc::getuid() };
    if peer_uid(&s) != Some(me) {
        logf!("refused a connection from another user");
        return;
    }
    let _ = s.set_write_timeout(Some(Duration::from_secs(10)));
    let Ok(w) = s.try_clone() else { return };
    let mut w = w;
    let r = BufReader::new(s);
    for line in r.lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<Request>(&line) {
            Ok(req) => objc2::rc::autoreleasepool(|_| dispatch(req)),
            Err(e) => Response::err(0, codes::PARSE, format!("bad request: {e}"), None),
        };
        if write_line(&mut w, &resp).is_err() {
            break;
        }
    }
}

type Out = Result<Value, RpcError>;

fn rpc(code: i32, msg: impl Into<String>) -> RpcError {
    RpcError { code, message: msg.into(), data: None }
}

fn params<T: serde::de::DeserializeOwned>(v: Value) -> Result<T, RpcError> {
    serde_json::from_value(v).map_err(|e| rpc(codes::INVALID_PARAMS, format!("invalid params: {e}")))
}

fn ok<T: Serialize>(v: T) -> Out {
    serde_json::to_value(v).map_err(|e| rpc(codes::INTERNAL, e.to_string()))
}

fn dispatch(req: Request) -> Response {
    let t = Instant::now();
    let id = req.id;
    let out: Out = match req.method.as_str() {
        method::HELLO => ok(hello()),
        method::APPS => trusted().and_then(|_| ok(apps::apps())),
        method::TREE => params(req.params).and_then(tree),
        method::ACT => params::<ActParams>(req.params).and_then(|p| trusted().and_then(|_| act::act(&p).and_then(ok))),
        method::CAPTURE => params(req.params).and_then(do_capture),
        method::OCR => params(req.params).and_then(do_ocr),
        method::SETTLE => params(req.params).and_then(settle),
        method::OPEN => params(req.params).and_then(open),
        method::POLICY => ok(policy::result()),
        method::STOP => {
            let was_running = crate::stop::request("axle stop");
            let _ = ghost_display::restore_all_on_stop("axle stop");
            stream_watch::stop_all();
            ok(axle_proto::StopResult { was_running, esc_available: crate::stop::esc_available() })
        }
        method::SCRIPT => params::<axle_proto::ScriptParams>(req.params).and_then(script),
        ghost_method::CREATE => params::<GhostDisplayCreateParams>(req.params).and_then(ghost_create),
        ghost_method::ATTACH => params::<GhostDisplayAttachParams>(req.params).and_then(ghost_attach),
        ghost_method::DETACH => params::<GhostDisplayDetachParams>(req.params).and_then(ghost_detach),
        ghost_method::DESTROY => params::<GhostDisplayDestroyParams>(req.params).and_then(ghost_destroy),
        ghost_method::STATUS => ok(ghost_display::status()),
        other => Err(rpc(codes::METHOD_NOT_FOUND, format!("unknown method {other}"))),
    };
    let outcome = match &out {
        Err(e) => format!("error {} {}", e.code, e.message),
        Ok(_) => "ok".into(),
    };
    if req.method != method::HELLO {
        logf!("{} id={} {}ms {}", req.method, id, t.elapsed().as_millis(), outcome);
    }
    match out {
        Ok(v) => Response::ok(id, v),
        Err(e) => Response::err(id, e.code, e.message, e.data),
    }
}

fn hello() -> Hello {
    Hello {
        protocol: PROTOCOL_VERSION,
        agent_version: env!("CARGO_PKG_VERSION").into(),
        pid: std::process::id(),
        exe: std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default(),
        grants: ax::grants(),
    }
}

fn trusted() -> Result<(), RpcError> {
    if ax::grants().accessibility {
        Ok(())
    } else {
        Err(rpc(codes::NOT_TRUSTED, "Axle.app has no Accessibility grant (System Settings → Privacy & Security → Accessibility); run `axle doctor`"))
    }
}

pub fn ax_fail(f: AxFail, target: &str) -> RpcError {
    match f {
        AxFail::AppNotFound => rpc(codes::APP_NOT_FOUND, format!("no running app matches {target:?} (see `apps`, or `open` it)")),
        AxFail::NoWindow => rpc(codes::NO_WINDOW, format!("{target:?} has no window (or none matches the window selector)")),
        AxFail::WindowGone => rpc(codes::WINDOW_GONE, format!("the window seen in {target:?} is gone (or the app restarted); look again")),
    }
}

fn observe_ok(info: &AppInfo) -> Result<String, RpcError> {
    policy::check_observe(info).map(|m| m.as_str().to_string()).map_err(|m| rpc(codes::POLICY, m))
}

/// Fallback deny check when `target` does not match a currently running app: refuse denied
/// bundle IDs or names with `codes::POLICY` ("denied") before `ax::pick` reports `AppNotFound`.
pub(crate) fn denied_target_fallback(target: &str) -> Result<(), RpcError> {
    let key = target.trim().trim_end_matches('/').rsplit('/').next().unwrap_or("").trim_end_matches(".app").trim();
    if key.is_empty() || key.parse::<i32>().is_ok() {
        return Ok(());
    }
    let guess = AppInfo { name: key.to_string(), pid: 0, bundle_id: Some(key.to_string()) };
    observe_ok(&guess).map(|_| ())
}

/// A denied app is refused before its windows are looked at, so the answer is "denied" whether
/// or not it has a window (a system alert app often has none) or is currently running.
pub fn denied_first(target: &str) -> Result<(), RpcError> {
    match ax::resolve_app(target) {
        Some(app) => observe_ok(&app).map(|_| ()),
        None => denied_target_fallback(target),
    }
}

fn tree(p: TreeParams) -> Out {
    trusted()?;
    denied_first(&p.target)?;
    let (info, ae, win) = ax::pick(&p.target, &p.window).map_err(|f| ax_fail(f, &p.target))?;
    let mode = observe_ok(&info)?;
    if let Some(s) = p.settle {
        observe::settle_now(info.pid, s);
    }
    let (snap, _) = ax::snapshot_of(info, &ae, &win, p.max_nodes.unwrap_or(ax::DEFAULT_MAX_NODES), p.max_depth.unwrap_or(ax::DEFAULT_MAX_DEPTH), &mode);
    ok(snap)
}

fn window_info(win: &ax::Ax) -> WindowInfo {
    WindowInfo { title: ax::attr_str(win.0, "AXTitle").unwrap_or_default(), frame: ax::screen_frame(win.0).unwrap_or_default(), cg_window_id: ax::window_id(win) }
}

fn need_screen() -> Result<(), RpcError> {
    if ax::grants().screen_recording {
        Ok(())
    } else {
        Err(rpc(codes::CAPTURE, "Axle.app has no Screen Recording grant; run `axle doctor`"))
    }
}

fn do_capture(p: CaptureParams) -> Out {
    need_screen()?;
    denied_first(&p.target)?;
    let (info, _ae, win) = ax::pick(&p.target, &p.window).map_err(|f| ax_fail(f, &p.target))?;
    observe_ok(&info)?;
    let wi = window_info(&win);
    let origin = (wi.frame.x, wi.frame.y);
    let shot = capture::capture_with_size(wi.cg_window_id, origin, Some((wi.frame.w, wi.frame.h)), p.rect, p.scale, p.max_dim).map_err(|m| rpc(codes::CAPTURE, m))?;
    let marked = if p.marks.is_empty() { None } else { Some(capture::draw_marks(&shot, origin, &p.marks).map_err(|m| rpc(codes::CAPTURE, m))?) };
    let bytes = capture::encode(marked.as_ref().unwrap_or(&shot.image), p.format, p.quality.unwrap_or(0.8)).map_err(|m| rpc(codes::CAPTURE, m))?;
    let (tiles, tile_cols) = if p.tile_hashes { capture::tile_hashes(&shot.image, 32) } else { (vec![], 0) };
    let c = shot.covered;
    ok(CaptureResult {
        data_b64: capture::base64(&bytes),
        mime: match p.format {
            axle_proto::ImageFormat::Jpeg => "image/jpeg".into(),
            axle_proto::ImageFormat::Png => "image/png".into(),
        },
        width: shot.image.width(),
        height: shot.image.height(),
        origin: Rect::new(c.x - origin.0, c.y - origin.1, c.w, c.h),
        px_per_pt: shot.px_per_pt,
        window: wi,
        ms: shot.ms,
        tiles,
        tile_cols,
    })
}

fn do_ocr(p: OcrParams) -> Out {
    need_screen()?;
    let t = Instant::now();
    denied_first(&p.target)?;
    let (info, ae, win) = ax::pick(&p.target, &p.window).map_err(|f| ax_fail(f, &p.target))?;
    observe_ok(&info)?;
    let wi = window_info(&win);
    let origin = (wi.frame.x, wi.frame.y);
    if p.regions && p.rect.is_none() {
        // Each custom-drawn region at up to 3×, then the app's pop-ups (decision 0003 §4).
        let w = ax::walk(&ae, &win, ax::DEFAULT_MAX_NODES, ax::DEFAULT_MAX_DEPTH);
        let mut regions = axle_core::custom::custom_regions(&w.root);
        let mut reads = if regions.is_empty() {
            let full = Rect::new(0.0, 0.0, wi.frame.w, wi.frame.h);
            regions.push(full);
            drawn::read_window(wi.cg_window_id, origin, None, drawn::upscale_for(&full), false).map_err(|m| rpc(codes::CAPTURE, m))?
        } else {
            drawn::read_regions(wi.cg_window_id, origin, &regions, false)
        };
        reads.extend(drawn::read_popups(info.pid, origin, false));
        let lines = reads.into_iter().map(|r| r.line).collect();
        return ok(OcrResult { lines, window: wi, ms: t.elapsed().as_millis() as u64, regions });
    }
    let up = p.upscale.unwrap_or(3.0).clamp(1.0, 4.0);
    let opts = incremental_ocr::IncrementalOcrOptions {
        fast: p.fast,
        words: false,
        upscale: Some(up),
        max_dim: 6000,
        allow_stream: true,
    };
    let inc = match p.rect {
        Some(r) => incremental_ocr::ocr_region_incremental(wi.cg_window_id, origin, r, &opts),
        None => incremental_ocr::ocr_window_incremental(wi.cg_window_id, origin, (wi.frame.w, wi.frame.h), &opts),
    };
    let lines = match inc {
        Ok(out) => out.reads.into_iter().map(|r| r.line).collect(),
        Err(_) => {
            let shot = capture::capture(wi.cg_window_id, origin, p.rect, Some(up), Some(6000)).map_err(|m| rpc(codes::CAPTURE, m))?;
            capture::ocr(&shot, origin, p.fast).map_err(|m| rpc(codes::CAPTURE, m))?
        }
    };
    ok(OcrResult { lines, window: wi, ms: t.elapsed().as_millis() as u64, regions: vec![] })
}

fn settle(p: SettleParams) -> Out {
    trusted()?;
    let info = ax::resolve_app(&p.target).ok_or_else(|| ax_fail(AxFail::AppNotFound, &p.target))?;
    ok(observe::settle_now(info.pid, p.settle))
}

/// Extensions `open` refuses: they run code or open URLs rather than documents.
const RUNNABLE: &[&str] = &["command", "sh", "zsh", "bash", "tool", "terminal", "workflow", "scpt", "scptd", "applescript", "pkg", "mpkg", "webloc", "inetloc", "url", "fileloc", "jar", "py", "rb", "pl"];

fn script(p: axle_proto::ScriptParams) -> Out {
    let stopped = match p.op.as_str() {
        "begin" => {
            crate::stop::script_begin(p.app.as_deref().unwrap_or("an app"), p.lease_ms);
            false
        }
        "poll" => crate::stop::script_poll(p.lease_ms),
        "end" => crate::stop::script_end(),
        other => return Err(rpc(codes::INVALID_PARAMS, format!("script op {other:?}: begin, poll or end"))),
    };
    ok(axle_proto::ScriptResult { stopped, armed: crate::stop::script_armed(), esc_available: crate::stop::esc_available() })
}

fn open(p: OpenParams) -> Out {
    if p.what.contains("://") || p.what.starts_with("x-") {
        return Err(rpc(codes::POLICY, "open takes apps, files and folders, not URLs"));
    }
    let ext = Path::new(&p.what).extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
    if RUNNABLE.contains(&ext.as_str()) {
        return Err(rpc(codes::POLICY, format!("open refuses .{ext} files: they run code or open URLs")));
    }
    for name in [Some(p.what.as_str()), p.with.as_deref()].into_iter().flatten() {
        let key = name.rsplit('/').next().unwrap_or(name).trim_end_matches(".app");
        let guess = AppInfo { name: key.to_string(), pid: 0, bundle_id: Some(key.to_string()) };
        let (mode, why) = policy::decide(&guess);
        if mode == policy::Mode::Deny {
            return Err(rpc(codes::POLICY, format!("policy: {key} is denied ({why})")));
        }
        if p.with.as_deref() == Some(name) && mode < policy::Mode::Full {
            return Err(rpc(codes::POLICY, format!("policy: opening files with {key} needs full mode; it is {} ({why})", mode.as_str())));
        }
    }
    // A document or folder goes to its default app: that app's mode decides, and executables
    // never open (an extensionless script with the x bit runs in Terminal).
    let looks_like_path = p.what.starts_with('/') || p.what.starts_with('~');
    if p.with.is_none() && looks_like_path && !p.what.trim_end_matches('/').ends_with(".app") {
        let path = match p.what.strip_prefix("~/") {
            Some(rest) => format!("{}/{rest}", std::env::var("HOME").unwrap_or_default()),
            None => p.what.clone(),
        };
        use std::os::unix::fs::PermissionsExt;
        if let Ok(m) = std::fs::metadata(&path) {
            if m.is_file() && m.permissions().mode() & 0o111 != 0 {
                return Err(rpc(codes::POLICY, "open refuses executable files: opening one runs it"));
            }
        }
        if let Some(h) = apps::default_handler(&path) {
            let (mode, why) = policy::decide(&h);
            let keys = policy::keys_of(&h);
            if axle_core::policy::cap_reason(&keys).is_some_and(|r| r.starts_with("terminal")) {
                return Err(rpc(codes::POLICY, format!("open refuses files that open in a terminal ({})", h.name)));
            }
            if mode < policy::Mode::Click {
                return Err(rpc(codes::POLICY, format!("policy: this file opens in {}, which is in {} mode ({why}); opening it needs click", h.name, mode.as_str())));
            }
        }
    }
    let r = apps::open(&p).map_err(|m| rpc(codes::ACTION_FAILED, m))?;
    logf!("open {:?} with={:?} activate={} → {} pid {} launched={}", p.what, p.with, p.activate, r.app.name, r.app.pid, r.launched);
    ok(r)
}

fn ghost_err(e: ghost_display::GhostError) -> RpcError {
    match e {
        ghost_display::GhostError::Unsupported(m) => {
            RpcError { code: ghost_codes::UNSUPPORTED, message: m, data: Some(serde_json::json!({"kind": "unsupported"})) }
        }
        ghost_display::GhostError::Invalid(m) => rpc(codes::INVALID_PARAMS, m),
        ghost_display::GhostError::NotFound(m) => rpc(codes::NO_WINDOW, m),
        ghost_display::GhostError::Failed(m) => rpc(codes::ACTION_FAILED, m),
    }
}

fn ghost_create(p: GhostDisplayCreateParams) -> Out {
    need_screen()?;
    ghost_display::create(&p).map_err(ghost_err).and_then(ok)
}

fn ghost_attach(p: GhostDisplayAttachParams) -> Out {
    trusted()?;
    need_screen()?;
    denied_first(&p.target)?;
    let (info, _ae, win) = ax::pick(&p.target, &p.window).map_err(|f| ax_fail(f, &p.target))?;
    let (mode, why) = policy::decide(&info);
    if mode < policy::Mode::Click {
        return Err(rpc(
            codes::POLICY,
            format!("policy: {} is in {} mode ({why}); moving a window to a ghost display needs click", info.name, mode.as_str()),
        ));
    }
    let wi = window_info(&win);
    ghost_display::attach_window(info.pid, wi.cg_window_id, info.name, wi.frame, p.display_id)
        .map_err(ghost_err)
        .and_then(ok)
}

fn ghost_detach(p: GhostDisplayDetachParams) -> Out {
    if p.all {
        return ok(ghost_display::detach_all());
    }
    let wid = if let Some(id) = p.window_id {
        id
    } else if let Some(target) = &p.target {
        trusted()?;
        let (_info, _ae, win) = ax::pick(target, &p.window).map_err(|f| ax_fail(f, target))?;
        ax::window_id(&win)
    } else {
        return ok(ghost_display::detach_all());
    };
    ghost_display::detach_window(wid).map_err(ghost_err).and_then(ok)
}

fn ghost_destroy(p: GhostDisplayDestroyParams) -> Out {
    ghost_display::destroy(p.display_id, p.all).map_err(ghost_err).and_then(ok)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn denied_target_fallback_refuses_denied_apps_even_when_not_running() {
        for denied in ["com.google.antigravity", "Antigravity", "System Settings.app", "com.1password.1password", "UserNotificationCenter"] {
            let err = denied_target_fallback(denied).expect_err(&format!("{denied} should be denied"));
            assert_eq!(err.code, codes::POLICY, "{denied} must return POLICY code 8");
            assert!(err.message.to_lowercase().contains("denied"), "{denied} error should say denied: {}", err.message);
        }
        // Non-denied, empty, or numeric PID targets pass through to ax::pick (AppNotFound).
        assert!(denied_target_fallback("NoSuchOrdinaryApp").is_ok());
        assert!(denied_target_fallback("999999").is_ok());
        assert!(denied_target_fallback("   ").is_ok());
    }
}
