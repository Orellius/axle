//! `axle`: command line front end for the axle agent.

mod doctor;
mod launchagent;

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use axle_core::page::{page_for_index, paginate, DEFAULT_TOKEN_BUDGET};
use axle_core::prefs::{
    load_from_path, parse_toggle, resolve_cursor_overlay, resolve_live_narration,
    resolve_smart_bg_pointer, save_to_path, UseMode,
};
use axle_core::serialize::{lines, render, Options};
use axle_core::visual_diff::{self, decode_b64, VisualDiffOptions};
use axle_core::{diff, flatten, Fingerprint};
use axle_proto::{
    method, paths, ActParams, ActResult, AppsResult, CaptureParams, CaptureResult, Client, ClientError,
    Hello, ImageFormat, OcrParams, OcrResult, OpenParams, OpenResult, PolicyResult, Rect, Snapshot,
    Step, Target, TreeParams, WindowSel,
};

const USAGE: &str = "\
usage: axle <command> [args]

  doctor                          check identity, app, signature, LaunchAgent, socket, grants, logs
  tree <app> [options]            the app's front window as indexed text
      --page N                    page N (1-based) of a paged tree
      --from INDEX                the page holding INDEX
      --budget TOKENS             page budget (default 8000)
      --all                       no paging
      --no-prune                  keep empty containers and zero-size leaves
      --max-depth N               hide nodes deeper than N
      --json                      the raw snapshot as JSON
      --save FILE                 also save the snapshot JSON (for diff/press --seen)
  diff <app> <snapshot.json>      what changed since a saved snapshot
  visual-diff <base.png> <curr.png> [--threshold N] [--gap N] [--out F] [--json]
                                  pixel diff two PNGs (or --app <app> <base.png> for live window)
  press <app> <index> [--seen F]  press the element; the agent re-resolves the index against
                                  the fingerprint from snapshot F (default: a fresh walk) first
  act <app> <steps.json|-> [--window-id N] [--prompt-timeout-ms MS]
                                  run a batch of steps (JSON array), print the result; an app
                                  not granted the mode it needs asks in Axle's prompt
  apps                            running apps, their windows and policy modes
  capture <app> [--out F] [--rect x,y,w,h] [--scale S] [--max-dim N] [--png]
  ocr <app> [--rect x,y,w,h] [--upscale S] [--fast] [--regions]
  open <what> [--with APP] [--activate]   launch an app or open a file (background by default)
  policy                          the effective app policy
  mode [background|front] [--json]  show or set persistent Use Mode (background or front)
  overlay [on|off]                show or toggle the virtual cursor & activity indicator overlay
  narration [on|off]              show or toggle live step narration in the activity pill
  bg-pointer [on|off]             show or toggle Smart Background Pointer (S9b)
  stop                            stop the running act batch (like Esc while axle acts)
  quit                            cleanly stop Axle.app (restores displays/leases, exits 0)
  rpc <method> <params-json>      raw call to the agent (prints the JSON result)
  call <tool> [args-json]         one axle-mcp tool call (apps, open, state, find, act, zoom, run),
                                  through the same code as the MCP server; prints its text
  job wait|status|list|cancel     reactive wakeup, inspect, list, or cancel async axle-mcp jobs
  grants                          the agent's TCC grants
  request-grants                  show the system grant prompts for Axle.app
  install | uninstall | restart   manage the LaunchAgent (uninstall keeps the app, grants and logs)
  logs [-n N]                     the last N lines of the agent log (default 40)

<app> is a pid, bundle id, app name or executable name.";

fn main() -> ExitCode {
    // Die quietly on a closed pipe (`axle tree … | head`) instead of panicking.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    let args: Vec<String> = std::env::args().skip(1).collect();
    let r = match args.first().map(String::as_str) {
        Some("doctor") => return ExitCode::from(doctor::doctor() as u8),
        Some("tree") => cmd_tree(&args[1..]),
        Some("diff") => cmd_diff(&args[1..]),
        Some("visual-diff") => cmd_visual_diff(&args[1..]),
        Some("press") => cmd_press(&args[1..]),
        Some("act") => cmd_act(&args[1..]),
        Some("apps") => cmd_apps(),
        Some("capture") => cmd_capture(&args[1..]),
        Some("ocr") => cmd_ocr(&args[1..]),
        Some("open") => cmd_open(&args[1..]),
        Some("policy") => cmd_policy(),
        Some("mode") => cmd_mode(&args[1..]),
        Some("overlay") => cmd_overlay(&args[1..]),
        Some("narration") => cmd_narration(&args[1..]),
        Some("bg-pointer") => cmd_bg_pointer(&args[1..]),
        Some("stop") => cmd_stop(),
        Some("quit") => cmd_quit(),
        Some("rpc") => cmd_rpc(&args[1..]),
        Some("call") => cmd_call(&args[1..]),
        Some("job") => return cmd_job(&args[1..]),
        Some("grants") => cmd_grants(),
        Some("request-grants") => cmd_request_grants(),
        Some("install") => launchagent::install()
            .map(|_| println!("installed and started {}", paths::LAUNCH_AGENT_LABEL)),
        Some("uninstall") => launchagent::uninstall().map(|did| {
            println!(
                "{}",
                if did {
                    "LaunchAgent removed (Axle.app, its grants and the logs stay)"
                } else {
                    "nothing to uninstall"
                }
            )
        }),
        Some("restart") => {
            launchagent::restart().map(|_| println!("restarted {}", paths::LAUNCH_AGENT_LABEL))
        }
        Some("logs") => cmd_logs(&args[1..]),
        Some("-h") | Some("--help") | Some("help") | None => {
            println!("{USAGE}");
            Ok(())
        }
        Some(other) => Err(format!("unknown command {other:?}\n\n{USAGE}")),
    };
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("axle: {e}");
            ExitCode::FAILURE
        }
    }
}

struct Flags {
    positional: Vec<String>,
    opts: Vec<(String, Option<String>)>,
}

impl Flags {
    /// `takes_value`: flags that consume the next argument.
    fn parse(args: &[String], takes_value: &[&str]) -> Result<Flags, String> {
        let (mut positional, mut opts) = (vec![], vec![]);
        let mut it = args.iter();
        while let Some(a) = it.next() {
            if a.starts_with("--") || (a.starts_with('-') && a.len() == 2 && a.parse::<i64>().is_err()) {
                if takes_value.contains(&a.as_str()) {
                    let v = it.next().ok_or_else(|| format!("{a} needs a value"))?;
                    opts.push((a.clone(), Some(v.clone())));
                } else {
                    opts.push((a.clone(), None));
                }
            } else {
                positional.push(a.clone());
            }
        }
        Ok(Flags { positional, opts })
    }
    fn has(&self, f: &str) -> bool {
        self.opts.iter().any(|(k, _)| k == f)
    }
    fn get(&self, f: &str) -> Option<&str> {
        self.opts
            .iter()
            .find(|(k, _)| k == f)
            .and_then(|(_, v)| v.as_deref())
    }
    fn num(&self, f: &str) -> Result<Option<usize>, String> {
        self.get(f)
            .map(|v| {
                v.parse::<usize>()
                    .map_err(|_| format!("{f} wants a number, got {v:?}"))
            })
            .transpose()
    }
}

fn client() -> Result<Client, String> {
    Client::connect_default().map_err(|e| e.to_string())
}

fn err(e: ClientError) -> String {
    e.to_string()
}

fn snapshot(c: &mut Client, target: &str, max_depth: Option<usize>) -> Result<Snapshot, String> {
    c.call(
        method::TREE,
        &TreeParams {
            target: target.into(),
            window: WindowSel::default(),
            max_nodes: None,
            max_depth,
            settle: None,
        },
    )
    .map_err(err)
}

fn load_snapshot(path: &str) -> Result<Snapshot, String> {
    let s = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
    serde_json::from_str(&s).map_err(|e| format!("{path}: not a snapshot: {e}"))
}

fn header(s: &Snapshot) -> String {
    let f = s.window.frame;
    format!(
        "# {} (pid {}) window {:?} {}x{} at {},{} · walk {} ms{}",
        s.app.name,
        s.app.pid,
        s.window.title,
        f.w.round(),
        f.h.round(),
        f.x.round(),
        f.y.round(),
        s.walk_ms,
        if s.truncated { " · TRUNCATED" } else { "" }
    )
}

fn cmd_tree(args: &[String]) -> Result<(), String> {
    let fl = Flags::parse(args, &["--page", "--from", "--budget", "--max-depth", "--save"])?;
    let target = fl.positional.first().ok_or("tree needs an <app>")?;
    let mut c = client()?;
    let snap = snapshot(&mut c, target, None)?;
    if let Some(p) = fl.get("--save") {
        std::fs::write(p, serde_json::to_string(&snap).unwrap()).map_err(|e| format!("{p}: {e}"))?;
    }
    if fl.has("--json") {
        println!("{}", serde_json::to_string_pretty(&snap).unwrap());
        return Ok(());
    }
    let opts = Options {
        prune: !fl.has("--no-prune"),
        max_depth: fl.num("--max-depth")?,
    };
    let ls = lines(&snap.root, opts);
    let total = snap.root.count();
    println!("{}", header(&snap));
    if fl.has("--all") {
        println!("# nodes {total} · shown {}", ls.len());
        print!("{}", render(&ls));
        return Ok(());
    }
    let pages = paginate(&ls, fl.num("--budget")?.unwrap_or(DEFAULT_TOKEN_BUDGET));
    let pi = if let Some(from) = fl.num("--from")? {
        page_for_index(&pages, &ls, from).ok_or_else(|| format!("no node with index >= {from}"))?
    } else {
        let n = fl.num("--page")?.unwrap_or(1);
        if n == 0 || n > pages.len() {
            return Err(format!("page {n} out of range 1..={}", pages.len()));
        }
        n - 1
    };
    let p = &pages[pi];
    println!(
        "# nodes {total} · shown {} · page {}/{} · ~{} tokens",
        ls.len(),
        p.number,
        p.of,
        p.tokens
    );
    print!("{}", render(&ls[p.start..p.end]));
    if p.number < p.of {
        println!("# more: --page {} (or --from {})", p.number + 1, ls[p.end].index);
    }
    Ok(())
}

fn cmd_diff(args: &[String]) -> Result<(), String> {
    let fl = Flags::parse(args, &[])?;
    let (target, file) = match fl.positional.as_slice() {
        [t, f, ..] => (t, f),
        _ => return Err("diff needs <app> <snapshot.json>".into()),
    };
    let old = load_snapshot(file)?;
    let mut c = client()?;
    let new = snapshot(&mut c, target, None)?;
    print!(
        "{}",
        diff::render(&diff::diff(&old.root, &new.root), &old.root, &new.root)
    );
    Ok(())
}

fn cmd_visual_diff(args: &[String]) -> Result<(), String> {
    let fl = Flags::parse(
        args,
        &[
            "--app",
            "--window-id",
            "--rect",
            "--scale",
            "--max-dim",
            "--threshold",
            "--gap",
            "--out",
        ],
    )?;
    let threshold = match fl.num("--threshold")? {
        Some(t) if t <= 255 => t as u8,
        Some(t) => return Err(format!("--threshold {t} out of range 0..=255")),
        None => visual_diff::DEFAULT_CHANNEL_THRESHOLD,
    };
    let cluster_gap_px = match fl.num("--gap")? {
        Some(g) if g <= u32::MAX as usize => g as u32,
        Some(g) => return Err(format!("--gap {g} is too large")),
        None => visual_diff::DEFAULT_CLUSTER_GAP_PX,
    };
    let opts = VisualDiffOptions {
        threshold,
        cluster_gap_px,
        ..Default::default()
    };
    let out_path = fl.get("--out").map(Path::new);

    let report = if let Some(target) = fl.get("--app") {
        let baseline = fl
            .positional
            .first()
            .ok_or("visual-diff --app <app> needs <baseline.png>")?;
        let window = WindowSel {
            id: fl.num("--window-id")?.map(|n| n as u32),
            ..Default::default()
        };
        let p = CaptureParams {
            target: target.to_string(),
            window,
            rect: fl.get("--rect").map(parse_rect).transpose()?,
            max_dim: fl.num("--max-dim")?.map(|n| n as u32),
            scale: fl
                .get("--scale")
                .map(|s| {
                    s.parse::<f64>()
                        .map_err(|_| format!("--scale wants a number, got {s:?}"))
                })
                .transpose()?,
            format: ImageFormat::Png,
            quality: None,
            tile_hashes: false,
            marks: vec![],
        };
        let r: CaptureResult = client()?.call(method::CAPTURE, &p).map_err(err)?;
        let curr_png = decode_b64(&r.data_b64)?;
        visual_diff::compare_png_file_and_bytes(Path::new(baseline), &curr_png, &opts, out_path)
            .map_err(|e| e.to_string())?
    } else {
        let (baseline, current) = match fl.positional.as_slice() {
            [b, c] => (b, c),
            _ => {
                return Err(
                    "visual-diff needs <baseline.png> <current.png> (or --app <app> <baseline.png>)"
                        .into(),
                )
            }
        };
        visual_diff::compare_png_files(Path::new(baseline), Path::new(current), &opts, out_path)
            .map_err(|e| e.to_string())?
    };

    if fl.has("--json") {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?
        );
    } else {
        print!("{}", visual_diff::format_summary(&report));
    }
    Ok(())
}

fn cmd_press(args: &[String]) -> Result<(), String> {
    let fl = Flags::parse(args, &["--seen"])?;
    let (target, index) = match fl.positional.as_slice() {
        [t, i, ..] => (
            t,
            i.parse::<usize>()
                .map_err(|_| format!("index must be a number, got {i:?}"))?,
        ),
        _ => return Err("press needs <app> <index>".into()),
    };
    let mut c = client()?;
    let seen = match fl.get("--seen") {
        Some(f) => load_snapshot(f)?,
        None => snapshot(&mut c, target, None)?,
    };
    let flat = flatten(&seen.root);
    let fingerprint = Fingerprint::of(&flat, index)
        .ok_or_else(|| format!("index {index} is not in the snapshot ({} nodes)", flat.len()))?;
    let p = ActParams {
        target: target.clone(),
        window: WindowSel {
            id: Some(seen.window.cg_window_id),
            title: None,
            pid: Some(seen.app.pid),
        },
        steps: vec![Step::Press {
            target: Target::Index { index, fingerprint },
            front: false,
        }],
        settle: Default::default(),
        snapshot_after: true,
        prompt_timeout_ms: None,
        execution_policy: None,
    };
    let r: ActResult = c.call(method::ACT, &p).map_err(err)?;
    let s = &r.results[0];
    if let Some(e) = &s.error {
        return Err(format!("{} (code {})", e.message, e.code));
    }
    println!(
        "pressed [{}] via {} ({:?}) · settle {} ms, {} events",
        s.index.unwrap_or(index),
        s.method.as_deref().unwrap_or("?"),
        s.resolved,
        r.settle.waited_ms,
        r.settle.events
    );
    let Some(after) = r.snapshot else { return Ok(()) };
    if after.window.cg_window_id != seen.window.cg_window_id {
        println!(
            "# focus is now on another window ({:?}); no diff",
            after.window.title
        );
        return Ok(());
    }
    print!(
        "{}",
        diff::render(&diff::diff(&seen.root, &after.root), &seen.root, &after.root)
    );
    Ok(())
}

fn read_arg(a: &str) -> Result<String, String> {
    if a == "-" {
        let mut s = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut s).map_err(|e| e.to_string())?;
        Ok(s)
    } else if a.trim_start().starts_with(['[', '{']) {
        Ok(a.to_string())
    } else {
        std::fs::read_to_string(a).map_err(|e| format!("{a}: {e}"))
    }
}

fn parse_rect(s: &str) -> Result<Rect, String> {
    let v: Vec<f64> = s
        .split(',')
        .map(|x| x.trim().parse::<f64>())
        .collect::<Result<_, _>>()
        .map_err(|_| format!("rect wants x,y,w,h, got {s:?}"))?;
    match v.as_slice() {
        [x, y, w, h] => Ok(Rect::new(*x, *y, *w, *h)),
        _ => Err(format!("rect wants x,y,w,h, got {s:?}")),
    }
}

fn cmd_act(args: &[String]) -> Result<(), String> {
    let fl = Flags::parse(args, &["--window-id", "--prompt-timeout-ms"])?;
    let (target, steps) = match fl.positional.as_slice() {
        [t, s, ..] => (t, s),
        _ => return Err("act needs <app> <steps.json|->".into()),
    };
    let steps: Vec<Step> = serde_json::from_str(&read_arg(steps)?).map_err(|e| format!("steps: {e}"))?;
    let window = WindowSel {
        id: fl.num("--window-id")?.map(|n| n as u32),
        ..Default::default()
    };
    let r: ActResult = client()?
        .call(
            method::ACT,
            &ActParams {
                target: target.clone(),
                window,
                steps,
                settle: Default::default(),
                snapshot_after: false,
                prompt_timeout_ms: fl.num("--prompt-timeout-ms")?.map(|n| n as u64),
                execution_policy: None,
            },
        )
        .map_err(err)?;
    println!("{}", serde_json::to_string_pretty(&r).unwrap());
    if r.stopped_at.is_some() {
        return Err("a step failed".into());
    }
    Ok(())
}

fn cmd_apps() -> Result<(), String> {
    let r: AppsResult = client()?
        .call(method::APPS, &serde_json::json!({}))
        .map_err(err)?;
    for d in &r.displays {
        println!(
            "# display {} {}x{} at {},{} scale {}{}",
            d.index,
            d.frame.w,
            d.frame.h,
            d.frame.x,
            d.frame.y,
            d.scale,
            if d.main { " main" } else { "" }
        );
    }
    for a in &r.apps {
        let front = if a.app.pid == r.frontmost_pid {
            " FRONT"
        } else {
            ""
        };
        println!(
            "{} (pid {}, {}) mode={}{}{}",
            a.app.name,
            a.app.pid,
            a.app.bundle_id.as_deref().unwrap_or("-"),
            a.mode,
            front,
            if a.hidden { " hidden" } else { "" }
        );
        for w in &a.windows {
            println!(
                "    window {} {:?} {}x{} at {},{}{}",
                w.cg_window_id,
                w.title,
                w.frame.w,
                w.frame.h,
                w.frame.x,
                w.frame.y,
                if w.on_screen { "" } else { " off-screen" }
            );
        }
    }
    Ok(())
}

fn cmd_capture(args: &[String]) -> Result<(), String> {
    let fl = Flags::parse(args, &["--out", "--rect", "--scale", "--max-dim", "--quality"])?;
    let target = fl.positional.first().ok_or("capture needs an <app>")?;
    let png = fl.has("--png");
    let p = CaptureParams {
        target: target.clone(),
        window: WindowSel::default(),
        rect: fl.get("--rect").map(parse_rect).transpose()?,
        max_dim: fl.num("--max-dim")?.map(|n| n as u32),
        scale: fl
            .get("--scale")
            .map(|s| {
                s.parse::<f64>()
                    .map_err(|_| format!("--scale wants a number, got {s:?}"))
            })
            .transpose()?,
        format: if png { ImageFormat::Png } else { ImageFormat::Jpeg },
        quality: fl.get("--quality").and_then(|s| s.parse().ok()),
        tile_hashes: fl.has("--tiles"),
        marks: vec![],
    };
    let r: CaptureResult = client()?.call(method::CAPTURE, &p).map_err(err)?;
    let out = fl
        .get("--out")
        .map(str::to_string)
        .unwrap_or_else(|| format!("capture.{}", if png { "png" } else { "jpg" }));
    std::fs::write(&out, decode_b64(&r.data_b64)?).map_err(|e| format!("{out}: {e}"))?;
    println!(
        "{out}: {}x{} px, {:.2} px/pt, covers {:?} of {:?}, {} ms{}",
        r.width,
        r.height,
        r.px_per_pt,
        r.origin,
        r.window.title,
        r.ms,
        if r.tiles.is_empty() {
            String::new()
        } else {
            format!(", {} tiles", r.tiles.len())
        }
    );
    Ok(())
}

fn cmd_ocr(args: &[String]) -> Result<(), String> {
    let fl = Flags::parse(args, &["--rect", "--upscale"])?;
    let target = fl.positional.first().ok_or("ocr needs an <app>")?;
    let p = OcrParams {
        target: target.clone(),
        window: WindowSel::default(),
        rect: fl.get("--rect").map(parse_rect).transpose()?,
        upscale: fl.get("--upscale").and_then(|s| s.parse().ok()),
        fast: fl.has("--fast"),
        regions: fl.has("--regions"),
    };
    let r: OcrResult = client()?.call(method::OCR, &p).map_err(err)?;
    println!("# {} lines in {} ms ({:?})", r.lines.len(), r.ms, r.window.title);
    for g in &r.regions {
        println!("# region @{},{},{},{}", g.x, g.y, g.w, g.h);
    }
    for l in &r.lines {
        let pop = l.popup.map(|p| format!(" popup={p}")).unwrap_or_default();
        println!(
            "{:?} @{},{},{},{} conf={:.2}{pop}",
            l.text, l.frame.x, l.frame.y, l.frame.w, l.frame.h, l.confidence
        );
    }
    Ok(())
}

fn cmd_open(args: &[String]) -> Result<(), String> {
    let fl = Flags::parse(args, &["--with"])?;
    let what = fl.positional.first().ok_or("open needs <what>")?;
    let r: OpenResult = client()?
        .call(
            method::OPEN,
            &OpenParams {
                what: what.clone(),
                with: fl.get("--with").map(str::to_string),
                activate: fl.has("--activate"),
            },
        )
        .map_err(err)?;
    println!(
        "{} (pid {}){}",
        r.app.name,
        r.app.pid,
        if r.launched { " launched" } else { "" }
    );
    Ok(())
}

fn cmd_policy() -> Result<(), String> {
    let r: PolicyResult = client()?
        .call(method::POLICY, &serde_json::json!({}))
        .map_err(err)?;
    println!("# {} · default {}", r.path, r.default_mode);
    for e in &r.entries {
        println!("{:<8} {:<40} {}", e.mode, e.app, e.why);
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum ModeCmd {
    Show { json: bool },
    Set(UseMode),
}

fn parse_mode_args(args: &[String]) -> Result<ModeCmd, String> {
    let fl = Flags::parse(args, &[])?;
    let json = fl.has("--json");
    match fl.positional.as_slice() {
        [] => Ok(ModeCmd::Show { json }),
        [m] => UseMode::parse(m)
            .map(ModeCmd::Set)
            .ok_or_else(|| format!("unknown mode {m:?}; expected `background` or `front`")),
        _ => Err("usage: axle mode [background|front] [--json]".into()),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ToggleCmd {
    Show,
    Set(bool),
}

fn parse_toggle_args(cmd: &str, args: &[String]) -> Result<ToggleCmd, String> {
    let fl = Flags::parse(args, &[])?;
    match fl.positional.as_slice() {
        [] => Ok(ToggleCmd::Show),
        [v] => parse_toggle(v)
            .map(ToggleCmd::Set)
            .ok_or_else(|| format!("unknown {cmd} setting {v:?}; expected `on` or `off`")),
        _ => Err(format!("usage: axle {cmd} [on|off]")),
    }
}

fn cmd_mode(args: &[String]) -> Result<(), String> {
    let p = paths::prefs();
    match parse_mode_args(args)? {
        ModeCmd::Show { json } => {
            let loaded = load_from_path(&p);
            let env_ov = std::env::var("AXLE_OVERLAY").ok();
            let env_nar = std::env::var("AXLE_NARRATION").ok();
            let env_bg = std::env::var("AXLE_BG_POINTER").ok();
            let effective_overlay =
                resolve_cursor_overlay(loaded.prefs.cursor_overlay, env_ov.as_deref());
            let effective_narration =
                resolve_live_narration(loaded.prefs.live_narration, env_nar.as_deref());
            let effective_bg_pointer =
                resolve_smart_bg_pointer(loaded.prefs.smart_bg_pointer, env_bg.as_deref());
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "use_mode": loaded.prefs.use_mode.as_str(),
                        "label": loaded.prefs.use_mode.label(),
                        "cursor_overlay": loaded.prefs.cursor_overlay,
                        "effective_cursor_overlay": effective_overlay,
                        "live_narration": loaded.prefs.live_narration,
                        "effective_live_narration": effective_narration,
                        "smart_bg_pointer": loaded.prefs.smart_bg_pointer,
                        "effective_smart_bg_pointer": effective_bg_pointer,
                        "path": p.display().to_string(),
                        "exists": loaded.exists,
                        "error": loaded.error,
                    })
                );
            } else {
                println!(
                    "use_mode={} ({})",
                    loaded.prefs.use_mode.as_str(),
                    loaded.prefs.use_mode.label()
                );
                let ov_note = match env_ov {
                    Some(v) if effective_overlay != loaded.prefs.cursor_overlay => {
                        format!(" (overridden by AXLE_OVERLAY={v})")
                    }
                    _ => String::new(),
                };
                println!(
                    "cursor_overlay={}{}",
                    if loaded.prefs.cursor_overlay { "on" } else { "off" },
                    ov_note
                );
                let nar_note = match env_nar {
                    Some(v) if effective_narration != loaded.prefs.live_narration => {
                        format!(" (overridden by AXLE_NARRATION={v})")
                    }
                    _ => String::new(),
                };
                println!(
                    "live_narration={}{}",
                    if loaded.prefs.live_narration { "on" } else { "off" },
                    nar_note
                );
                let bg_note = match env_bg {
                    Some(v) if effective_bg_pointer != loaded.prefs.smart_bg_pointer => {
                        format!(" (overridden by AXLE_BG_POINTER={v})")
                    }
                    _ => String::new(),
                };
                println!(
                    "smart_bg_pointer={}{}",
                    if loaded.prefs.smart_bg_pointer {
                        "on"
                    } else {
                        "off"
                    },
                    bg_note
                );
                println!(
                    "prefs={}{}",
                    p.display(),
                    if loaded.exists {
                        ""
                    } else {
                        " (default; not yet written)"
                    }
                );
                if let Some(e) = loaded.error {
                    eprintln!(
                        "axle: warning: {} is malformed ({e}); using safe defaults",
                        p.display()
                    );
                }
            }
            Ok(())
        }
        ModeCmd::Set(mode) => {
            let mut prefs = load_from_path(&p).prefs;
            prefs.use_mode = mode;
            save_to_path(&p, &prefs)?;
            println!(
                "use_mode={} ({}) saved to {}",
                prefs.use_mode.as_str(),
                prefs.use_mode.label(),
                p.display()
            );
            Ok(())
        }
    }
}

fn cmd_overlay(args: &[String]) -> Result<(), String> {
    let p = paths::prefs();
    match parse_toggle_args("overlay", args)? {
        ToggleCmd::Show => {
            let loaded = load_from_path(&p);
            let env_ov = std::env::var("AXLE_OVERLAY").ok();
            let effective = resolve_cursor_overlay(loaded.prefs.cursor_overlay, env_ov.as_deref());
            println!(
                "cursor_overlay={}{}",
                if loaded.prefs.cursor_overlay { "on" } else { "off" },
                match env_ov {
                    Some(v) => format!(
                        " (effective={}, AXLE_OVERLAY={v})",
                        if effective { "on" } else { "off" }
                    ),
                    None => String::new(),
                }
            );
            Ok(())
        }
        ToggleCmd::Set(on) => {
            let mut prefs = load_from_path(&p).prefs;
            prefs.cursor_overlay = on;
            save_to_path(&p, &prefs)?;
            println!(
                "cursor_overlay={} saved to {}",
                if on { "on" } else { "off" },
                p.display()
            );
            Ok(())
        }
    }
}

fn cmd_narration(args: &[String]) -> Result<(), String> {
    let p = paths::prefs();
    match parse_toggle_args("narration", args)? {
        ToggleCmd::Show => {
            let loaded = load_from_path(&p);
            let env_val = std::env::var("AXLE_NARRATION").ok();
            let effective = resolve_live_narration(loaded.prefs.live_narration, env_val.as_deref());
            println!(
                "live_narration={}{}",
                if loaded.prefs.live_narration { "on" } else { "off" },
                match env_val {
                    Some(v) => format!(
                        " (effective={}, AXLE_NARRATION={v})",
                        if effective { "on" } else { "off" }
                    ),
                    None => String::new(),
                }
            );
            Ok(())
        }
        ToggleCmd::Set(on) => {
            let mut prefs = load_from_path(&p).prefs;
            prefs.live_narration = on;
            save_to_path(&p, &prefs)?;
            println!(
                "live_narration={} saved to {}",
                if on { "on" } else { "off" },
                p.display()
            );
            Ok(())
        }
    }
}

fn cmd_bg_pointer(args: &[String]) -> Result<(), String> {
    let p = paths::prefs();
    match parse_toggle_args("bg-pointer", args)? {
        ToggleCmd::Show => {
            let loaded = load_from_path(&p);
            let env_val = std::env::var("AXLE_BG_POINTER").ok();
            let effective = resolve_smart_bg_pointer(loaded.prefs.smart_bg_pointer, env_val.as_deref());
            println!(
                "smart_bg_pointer={}{}",
                if loaded.prefs.smart_bg_pointer {
                    "on"
                } else {
                    "off"
                },
                match env_val {
                    Some(v) => format!(
                        " (effective={}, AXLE_BG_POINTER={v})",
                        if effective { "on" } else { "off" }
                    ),
                    None => String::new(),
                }
            );
            Ok(())
        }
        ToggleCmd::Set(on) => {
            let mut prefs = load_from_path(&p).prefs;
            prefs.smart_bg_pointer = on;
            save_to_path(&p, &prefs)?;
            println!(
                "smart_bg_pointer={} saved to {}",
                if on { "on" } else { "off" },
                p.display()
            );
            Ok(())
        }
    }
}

fn pid_alive(pid: i32) -> bool {
    if pid <= 1 {
        return false;
    }
    let r = unsafe { libc::kill(pid, 0) };
    r == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

fn cmd_quit() -> Result<(), String> {
    let me = std::process::id() as i32;
    let mut pids: Vec<i32> = Vec::new();
    if let Ok(mut c) = Client::connect(&paths::socket(), std::time::Duration::from_secs(2)) {
        if let Ok(h) = c.call::<_, Hello>(method::HELLO, &serde_json::json!({})) {
            let p = h.pid as i32;
            if p > 1 && p != me {
                pids.push(p);
            }
        }
    }
    if let Some(Some(la_pid)) = launchagent::status() {
        let p = la_pid as i32;
        if p > 1 && p != me && !pids.contains(&p) {
            pids.push(p);
        }
    }
    if pids.is_empty() {
        println!("Axle is not running");
        return Ok(());
    }
    for &pid in &pids {
        let rc = unsafe { libc::kill(pid, libc::SIGTERM) };
        if rc != 0 {
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() != Some(libc::ESRCH) {
                return Err(format!("could not signal Axle pid {pid}: {e}"));
            }
        }
    }
    let start = std::time::Instant::now();
    while start.elapsed() < std::time::Duration::from_secs(3) {
        if pids.iter().all(|&p| !pid_alive(p)) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let still: Vec<i32> = pids.iter().copied().filter(|&p| pid_alive(p)).collect();
    if !still.is_empty() {
        return Err(format!(
            "Axle pid(s) {still:?} did not exit within 3 s after SIGTERM"
        ));
    }
    let list: Vec<String> = pids.iter().map(i32::to_string).collect();
    println!("Axle stopped cleanly (pid {})", list.join(", "));
    Ok(())
}

fn cmd_stop() -> Result<(), String> {
    let r: axle_proto::StopResult = client()?
        .call(method::STOP, &serde_json::json!({}))
        .map_err(err)?;
    println!(
        "{}",
        if r.was_running {
            "stopping the running batch"
        } else {
            "no batch is running"
        }
    );
    if !r.esc_available {
        println!("note: the Esc kill switch is unavailable (no keyboard event tap); see axle logs");
    }
    Ok(())
}

fn cmd_call(args: &[String]) -> Result<(), String> {
    let (tool, a) = match args {
        [t, a, ..] => (t, read_arg(a)?),
        [t] => (t, "{}".to_string()),
        _ => return Err("call needs <tool> [args-json]".into()),
    };
    let a: serde_json::Value = serde_json::from_str(&a).map_err(|e| format!("args: {e}"))?;
    let out = axle_mcp::Server::new().call_tool(tool, &a);
    println!("{}", out.joined_text());
    // `AXLE_CALL_IMAGES=DIR` saves each image as DIR/<tool>-<n>.jpg|png (to look at it).
    let save = std::env::var_os("AXLE_CALL_IMAGES");
    for (k, c) in out.content.iter().filter(|c| c["type"] == "image").enumerate() {
        let mime = c["mimeType"].as_str().unwrap_or("?");
        let data = c["data"].as_str().unwrap_or("");
        match &save {
            Some(dir) => {
                let ext = if mime == "image/png" { "png" } else { "jpg" };
                let path = std::path::Path::new(dir).join(format!("{tool}-{k}.{ext}"));
                let bytes = decode_b64(data).map_err(|_| "image data is not base64".to_string())?;
                std::fs::write(&path, bytes).map_err(|e| format!("{}: {e}", path.display()))?;
                println!("(+ image {mime}, saved to {})", path.display());
            }
            None => println!(
                "(+ image {mime}, {} base64 chars; set AXLE_CALL_IMAGES=DIR to save it)",
                data.len()
            ),
        }
    }
    if out.is_error {
        return Err(format!("{tool} returned an error"));
    }
    Ok(())
}

fn cmd_rpc(args: &[String]) -> Result<(), String> {
    let (m, p) = match args {
        [m, p, ..] => (m, read_arg(p)?),
        [m] => (m, "{}".to_string()),
        _ => return Err("rpc needs <method> [params-json]".into()),
    };
    let params: serde_json::Value = serde_json::from_str(&p).map_err(|e| format!("params: {e}"))?;
    let v: serde_json::Value = client()?.call(m, &params).map_err(err)?;
    println!("{}", serde_json::to_string_pretty(&v).unwrap());
    Ok(())
}

fn cmd_grants() -> Result<(), String> {
    let h: Hello = client()?
        .call(method::HELLO, &serde_json::json!({}))
        .map_err(err)?;
    println!(
        "accessibility={} screen_recording={}",
        h.grants.accessibility, h.grants.screen_recording
    );
    Ok(())
}

fn cmd_request_grants() -> Result<(), String> {
    // Through LaunchServices, so the prompts name Axle.app, not the terminal.
    let st = Command::new("open")
        .args(["-n", "-g"])
        .arg(paths::app())
        .args(["--args", "request-grants"])
        .status()
        .map_err(|e| e.to_string())?;
    if !st.success() {
        return Err("open failed".into());
    }
    println!("asked macOS to show the grant prompts for Axle.app; turn on Accessibility and Screen Recording in System Settings → Privacy & Security");
    Ok(())
}

fn cmd_logs(args: &[String]) -> Result<(), String> {
    let fl = Flags::parse(args, &["-n"])?;
    let n = fl.num("-n")?.unwrap_or(40);
    let path: PathBuf = paths::log_dir().join("agent.log");
    let s = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let all: Vec<&str> = s.lines().collect();
    for l in &all[all.len().saturating_sub(n)..] {
        println!("{l}");
    }
    Ok(())
}

fn cmd_job(args: &[String]) -> ExitCode {
    use axle_mcp::jobs::{
        cli_exit_code, client_cancel_job, client_job_status, client_list_jobs, client_wait_job,
        socket_dir, JobStatus,
    };
    let dir = socket_dir();
    match args.first().map(String::as_str) {
        Some("wait") => {
            let flags = match Flags::parse(&args[1..], &["--timeout-ms"]) {
                Ok(f) => f,
                Err(e) => {
                    eprintln!("axle job wait: {e}");
                    return ExitCode::from(2);
                }
            };
            let Some(id) = flags.positional.first() else {
                eprintln!("Usage: axle job wait <job_id> [--timeout-ms 300000]");
                return ExitCode::from(2);
            };
            let timeout_ms = flags
                .opts
                .iter()
                .find(|(k, _)| k == "--timeout-ms")
                .and_then(|(_, v)| v.as_deref())
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(300_000);
            match client_wait_job(&dir, id, timeout_ms) {
                Ok((snap, waited_ms)) => {
                    match snap.status {
                        JobStatus::Working => {
                            println!(
                                "[status=running | job_id={} | waited={}ms | elapsed={}ms]\nNo news. The wait ended after {} seconds.",
                                snap.id, waited_ms, snap.elapsed_ms, waited_ms / 1000
                            );
                        }
                        JobStatus::Completed | JobStatus::Failed | JobStatus::Cancelled => {
                            println!(
                                "[status={} | job_id={} | waited={}ms | duration={}ms]\n{}",
                                snap.status.as_tool_str(),
                                snap.id,
                                waited_ms,
                                snap.elapsed_ms,
                                snap.joined_text()
                            );
                        }
                    }
                    ExitCode::from(cli_exit_code(snap.status))
                }
                Err(e) => {
                    eprintln!("axle job wait: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        Some("status") => {
            let Some(id) = args.get(1) else {
                eprintln!("Usage: axle job status <job_id>");
                return ExitCode::from(2);
            };
            match client_job_status(&dir, id) {
                Ok(snap) => {
                    println!(
                        "[status={} | job_id={} | tool={} | elapsed={}ms]\n{}",
                        snap.status.as_tool_str(),
                        snap.id,
                        snap.tool,
                        snap.elapsed_ms,
                        snap.joined_text()
                    );
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("axle job status: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        Some("list") => {
            let jobs = client_list_jobs(&dir);
            if jobs.is_empty() {
                println!("[no active or recent axle background jobs]");
            } else {
                for j in jobs {
                    println!(
                        "{}: status={} tool={} elapsed={}ms {}",
                        j.id,
                        j.status.as_tool_str(),
                        j.tool,
                        j.elapsed_ms,
                        j.summary
                    );
                }
            }
            ExitCode::SUCCESS
        }
        Some("cancel") => {
            let Some(id) = args.get(1) else {
                eprintln!("Usage: axle job cancel <job_id>");
                return ExitCode::from(2);
            };
            match client_cancel_job(&dir, id) {
                Ok(snap) => {
                    println!("[status=failed | job_id={}]\n{}", snap.id, snap.status_message);
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("axle job cancel: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        _ => {
            eprintln!("Usage: axle job <wait|status|list|cancel> [args]");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(xs: &[&str]) -> Vec<String> {
        xs.iter().map(|x| (*x).to_string()).collect()
    }

    #[test]
    fn decode_b64_handles_padding_whitespace_and_invalid_input() {
        assert_eq!(decode_b64("SGVsbG8=").unwrap(), b"Hello");
        assert_eq!(decode_b64("SGVs\nbG8sIHdvcmxkIQ==").unwrap(), b"Hello, world!");
        assert_eq!(decode_b64("").unwrap(), b"");
        assert!(decode_b64("!!!").is_err());
    }

    #[test]
    fn mode_arg_parsing_handles_show_set_and_errors() {
        assert_eq!(parse_mode_args(&s(&[])).unwrap(), ModeCmd::Show { json: false });
        assert_eq!(
            parse_mode_args(&s(&["--json"])).unwrap(),
            ModeCmd::Show { json: true }
        );
        assert_eq!(
            parse_mode_args(&s(&["background"])).unwrap(),
            ModeCmd::Set(UseMode::Background)
        );
        assert_eq!(
            parse_mode_args(&s(&["BG"])).unwrap(),
            ModeCmd::Set(UseMode::Background)
        );
        assert_eq!(
            parse_mode_args(&s(&["front"])).unwrap(),
            ModeCmd::Set(UseMode::Front)
        );
        assert_eq!(
            parse_mode_args(&s(&["fg"])).unwrap(),
            ModeCmd::Set(UseMode::Front)
        );
        assert!(parse_mode_args(&s(&["bogus"])).is_err());
        assert!(parse_mode_args(&s(&["front", "extra"])).is_err());
    }

    #[test]
    fn toggle_arg_parsing_handles_overlay_narration_and_bg_pointer() {
        for cmd in ["overlay", "narration", "bg-pointer"] {
            assert_eq!(parse_toggle_args(cmd, &s(&[])).unwrap(), ToggleCmd::Show);
            assert_eq!(parse_toggle_args(cmd, &s(&["on"])).unwrap(), ToggleCmd::Set(true));
            assert_eq!(parse_toggle_args(cmd, &s(&["1"])).unwrap(), ToggleCmd::Set(true));
            assert_eq!(
                parse_toggle_args(cmd, &s(&["off"])).unwrap(),
                ToggleCmd::Set(false)
            );
            assert_eq!(
                parse_toggle_args(cmd, &s(&["false"])).unwrap(),
                ToggleCmd::Set(false)
            );
            assert!(parse_toggle_args(cmd, &s(&["maybe"])).is_err());
            assert!(parse_toggle_args(cmd, &s(&["on", "off"])).is_err());
        }
    }

    #[test]
    fn visual_diff_cli_validates_args_and_diffs_png_files() {
        assert!(cmd_visual_diff(&s(&[])).is_err());
        assert!(cmd_visual_diff(&s(&["only_one.png"])).is_err());
        assert!(cmd_visual_diff(&s(&["--threshold", "300", "a.png", "b.png"])).is_err());

        let dir = std::env::temp_dir().join(format!("axle-cli-vdiff-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.png");
        let b = dir.join("b.png");
        let out = dir.join("diff.png");
        let rgba = vec![40u8; 32 * 24 * 4];
        let png = visual_diff::encode_rgba_png(32, 24, &rgba).unwrap();
        std::fs::write(&a, &png).unwrap();
        std::fs::write(&b, &png).unwrap();

        cmd_visual_diff(&s(&[
            &a.to_string_lossy(),
            &b.to_string_lossy(),
            "--out",
            &out.to_string_lossy(),
            "--json",
        ]))
        .unwrap();
        assert!(out.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
