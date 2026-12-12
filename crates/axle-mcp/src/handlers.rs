//! Tool handlers for `apps`, `open`, `state`, `find`, `zoom`, `act`, and `run`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

use axle_core::query::{self, Spec};
use axle_core::serialize::describe;
use axle_core::visual_diff::{self, VisualDiffOptions};
use axle_core::{flatten, Fingerprint, Rect};
use axle_proto::{
    codes, method, paths, ActParams, ActResult, AppsResult, CaptureParams, CaptureResult, ImageFormat,
    MarkBox, OcrParams, OcrResult, OpenParams, OpenResult, ScriptParams, ScriptResult, Settle, Step,
    WindowSel,
};
use serde_json::{json, Value};

use crate::format::{
    diff_text_flat, header, outside, pixels_line, popup_line, rect_list, step_line, tree_text_flat, ui,
    DIFF_TOKEN_LIMIT, FIRST_LOOK, FULL,
};
use crate::parse::{bool_arg, f64_arg, need_app, str_arg, u64_arg, window_sel, McpError, McpResult};
use crate::protocol::log;
use crate::record;
use crate::run_host::RunHost;
use crate::script;
use crate::server::{Key, Mark, Output, Server, Shown, DEFAULT_MAX_DIM, MAX_AX_MARKS, MAX_OCR_MARKS};

impl Server {
    pub(crate) fn apps(&mut self) -> McpResult<Output> {
        let r: AppsResult = self.call(method::APPS, &json!({}))?;
        let mut s = String::new();
        for d in &r.displays {
            let _ = writeln!(
                s,
                "display {}: {}x{} at {},{} scale {}{}",
                d.index,
                d.frame.w,
                d.frame.h,
                d.frame.x,
                d.frame.y,
                d.scale,
                if d.main { " (main)" } else { "" }
            );
        }
        for a in &r.apps {
            let _ = write!(
                s,
                "{} (pid {}{}) mode={}",
                outside(&a.app.name),
                a.app.pid,
                a.app
                    .bundle_id
                    .as_deref()
                    .map(|b| format!(", {}", outside(b)))
                    .unwrap_or_default(),
                a.mode
            );
            if a.app.pid == r.frontmost_pid {
                s.push_str(" FRONT");
            }
            if a.hidden {
                s.push_str(" hidden");
            }
            s.push('\n');
            for w in &a.windows {
                let _ = writeln!(
                    s,
                    "  window {} {:?} {}x{} at {},{}{}",
                    w.cg_window_id,
                    outside(&w.title),
                    w.frame.w,
                    w.frame.h,
                    w.frame.x,
                    w.frame.y,
                    if w.on_screen {
                        ""
                    } else {
                        " (minimized or other Space)"
                    }
                );
            }
        }
        Ok(Output::text(s))
    }

    pub(crate) fn open(&mut self, a: &Value) -> McpResult<Output> {
        let what = str_arg(a, "what").ok_or_else(|| McpError::invalid("`what` is required"))?;
        let r: OpenResult = self.call(
            method::OPEN,
            &OpenParams {
                what: what.into(),
                with: str_arg(a, "with").map(str::to_string),
                activate: bool_arg(a, "activate"),
            },
        )?;
        Ok(Output::text(if r.app.pid > 0 {
            format!(
                "{} (pid {}) {}",
                outside(&r.app.name),
                r.app.pid,
                if r.launched { "launched" } else { "already running" }
            )
        } else {
            "opened with its default app".into()
        }))
    }

    pub(crate) fn state(&mut self, a: &Value) -> McpResult<Output> {
        let mode = str_arg(a, "mode").unwrap_or("auto");
        if mode == "visual_diff" {
            return self.visual_diff(a);
        }
        let app = need_app(a)?;
        let sel = self.sel(&app, a);
        match mode {
            "image" | "region" => {
                let rect = if mode == "region" {
                    match (f64_arg(a, "x"), f64_arg(a, "y"), f64_arg(a, "w"), f64_arg(a, "h")) {
                        (Some(x), Some(y), Some(w), Some(h)) => Some(Rect::new(x, y, w, h)),
                        _ => {
                            return Err(McpError::invalid(
                                "mode=region needs x, y, w, h (window points)",
                            ))
                        }
                    }
                } else {
                    None
                };
                let max_dim = u64_arg(a, "max_dim").map(|v| v as u32).unwrap_or(DEFAULT_MAX_DIM);
                if bool_arg(a, "marks") {
                    return self.marked_image(&app, sel, rect, max_dim);
                }
                let p = CaptureParams {
                    target: app.clone(),
                    window: sel,
                    rect,
                    max_dim: Some(max_dim),
                    scale: None,
                    format: ImageFormat::Jpeg,
                    quality: Some(0.8),
                    tile_hashes: false,
                    marks: vec![],
                };
                let c: CaptureResult = self.call(method::CAPTURE, &p)?;
                let pid = self.pid_of(&app, c.window.cg_window_id);
                let id = self.new_cap(&app, &c, pid);
                Ok(Output::text(Self::cap_line(&id, &c)).image(&c))
            }
            "ocr" => {
                let rect = match (f64_arg(a, "x"), f64_arg(a, "y"), f64_arg(a, "w"), f64_arg(a, "h")) {
                    (Some(x), Some(y), Some(w), Some(h)) => Some(Rect::new(x, y, w, h)),
                    _ => None,
                };
                let regions = rect.is_none();
                let r: OcrResult = self.call(
                    method::OCR,
                    &OcrParams {
                        target: app.clone(),
                        window: sel,
                        rect,
                        upscale: None,
                        fast: false,
                        regions,
                    },
                )?;
                let mut body = String::new();
                for l in &r.lines {
                    let pop = l.popup.map(|p| format!(" (pop-up {p})")).unwrap_or_default();
                    let _ = writeln!(
                        body,
                        "{:?} @{},{},{},{}{pop}{}",
                        l.text,
                        l.frame.x,
                        l.frame.y,
                        l.frame.w,
                        l.frame.h,
                        if l.confidence < 0.5 {
                            " (low confidence)"
                        } else {
                            ""
                        }
                    );
                }
                let pid = self.pid_of(&app, r.window.cg_window_id);
                self.saw(&app, pid, r.window.cg_window_id);
                let read = if r.regions.is_empty() {
                    String::new()
                } else {
                    format!("; read {}", rect_list(&r.regions))
                };
                let head = format!(
                    "# OCR of window {} {:?}: {} lines, boxes in window points{read} ({} ms)\n",
                    r.window.cg_window_id,
                    outside(&r.window.title),
                    r.lines.len(),
                    r.ms
                );
                Ok(Output::text(
                    head + &ui(&self.app_name(&app, r.window.cg_window_id), &body),
                ))
            }
            "tree" | "diff" | "auto" => {
                let page = u64_arg(a, "page").map(|v| v as usize);
                let from = u64_arg(a, "from").map(|v| v as usize);
                // Later pages and `from` reuse the walk the model is paging through.
                if mode == "tree" && (page.is_some_and(|p| p > 1) || from.is_some()) {
                    if let Some(k) = self.key_for(&app, a) {
                        if let Some(s) = self.cache.get(&k) {
                            let flat = flatten(&s.root);
                            let (text, printed) = tree_text_flat(s, &flat, page, from, FULL)?;
                            let fps: Vec<(usize, Fingerprint)> = printed
                                .iter()
                                .filter_map(|&i| Fingerprint::of(&flat, i).map(|fp| (i, fp)))
                                .collect();
                            if !fps.is_empty() {
                                self.shown.entry(k).or_default().extend(fps);
                            }
                            return Ok(Output::text(text));
                        }
                    }
                }
                let snap = self.tree(&app, sel, mode != "tree")?;
                let key = (snap.app.pid, snap.window.cg_window_id);
                let new_flat = flatten(&snap.root);
                let mut refresh = vec![];
                let (text, printed) = match (mode, self.cache.get(&key)) {
                    ("tree", _) => tree_text_flat(&snap, &new_flat, page, from, FULL)?,
                    (_, None) => tree_text_flat(&snap, &new_flat, page, from, FIRST_LOOK)?,
                    ("diff", Some(old)) => {
                        let (d, _, p, r) = diff_text_flat(old, &snap, &new_flat);
                        refresh = r;
                        (d, p)
                    }
                    (_, Some(old)) => {
                        let (d, tokens, p, r) = diff_text_flat(old, &snap, &new_flat);
                        if tokens <= DIFF_TOKEN_LIMIT {
                            refresh = r;
                            (d, p)
                        } else {
                            tree_text_flat(&snap, &new_flat, None, None, FIRST_LOOK)?
                        }
                    }
                };
                self.show_flat(key, &new_flat, &printed);
                self.refresh_known_flat(key, &new_flat, &refresh);
                drop(new_flat);
                self.remember_owned(&app, snap);
                Ok(Output::text(text))
            }
            other => Err(McpError::invalid(format!(
                "unknown mode {other:?} (auto, tree, diff, ocr, image, region, visual_diff)"
            ))),
        }
    }

    fn visual_diff(&mut self, a: &Value) -> McpResult<Output> {
        let baseline = str_arg(a, "baseline")
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| McpError::invalid("mode=visual_diff needs `baseline` (PNG path)"))?;
        let threshold = match u64_arg(a, "threshold") {
            Some(t) if t <= 255 => t as u8,
            Some(t) => return Err(McpError::invalid(format!("threshold {t} out of range 0..=255"))),
            None => visual_diff::DEFAULT_CHANNEL_THRESHOLD,
        };
        let cluster_gap_px = match u64_arg(a, "gap") {
            Some(g) if g <= u32::MAX as u64 => g as u32,
            Some(g) => return Err(McpError::invalid(format!("gap {g} is too large"))),
            None => visual_diff::DEFAULT_CLUSTER_GAP_PX,
        };
        let opts = VisualDiffOptions {
            threshold,
            cluster_gap_px,
            ..Default::default()
        };
        let out_path: Option<PathBuf> = match str_arg(a, "diff_out").map(str::trim) {
            Some("") | None => None,
            Some(raw) => Some(resolve_mcp_diff_out(raw)?),
        };

        let report = if let Some(current) = str_arg(a, "current").filter(|s| !s.trim().is_empty()) {
            visual_diff::compare_png_files(
                Path::new(baseline),
                Path::new(current),
                &opts,
                out_path.as_deref(),
            )
            .map_err(|e| McpError::invalid(e.to_string()))?
        } else {
            let app = need_app(a)?;
            let sel = self.sel(&app, a);
            let rect = match (f64_arg(a, "x"), f64_arg(a, "y"), f64_arg(a, "w"), f64_arg(a, "h")) {
                (Some(x), Some(y), Some(w), Some(h)) => Some(Rect::new(x, y, w, h)),
                _ => None,
            };
            let max_dim = u64_arg(a, "max_dim").map(|v| v as u32);
            let p = CaptureParams {
                target: app.clone(),
                window: sel,
                rect,
                max_dim,
                scale: None,
                format: ImageFormat::Png,
                quality: None,
                tile_hashes: false,
                marks: vec![],
            };
            let c: CaptureResult = self.call(method::CAPTURE, &p)?;
            let pid = self.pid_of(&app, c.window.cg_window_id);
            self.saw(&app, pid, c.window.cg_window_id);
            let png_bytes = visual_diff::decode_b64(&c.data_b64)
                .map_err(|e| McpError::invalid(format!("captured PNG base64 decode failed: {e}")))?;
            visual_diff::compare_png_file_and_bytes(
                Path::new(baseline),
                &png_bytes,
                &opts,
                out_path.as_deref(),
            )
            .map_err(|e| McpError::invalid(e.to_string()))?
        };

        Ok(Output::text(visual_diff::format_summary(&report)))
    }

    pub(crate) fn find(&mut self, a: &Value) -> McpResult<Output> {
        let app = need_app(a)?;
        let spec = Spec {
            text: str_arg(a, "label"),
            role: str_arg(a, "role"),
            id: str_arg(a, "id"),
        };
        if spec.is_empty() {
            return Err(McpError::invalid("find needs label, role or id"));
        }
        let sel = self.sel(&app, a);
        let snap = self.tree(&app, sel, false)?;
        let limit = u64_arg(a, "limit").unwrap_or(25).clamp(1, 200) as usize;
        let flat = flatten(&snap.root);
        let hits = query::rank_all(&flat, &spec);
        let mut body = String::new();
        let printed: Vec<usize> = hits.iter().take(limit).map(|h| h.1).collect();
        for i in &printed {
            let _ = writeln!(body, "[{i}] {}", describe(flat[*i].node));
        }
        let mut out = format!("{} · {} match(es)\n", header(&snap), hits.len());
        if !hits.is_empty() {
            out.push_str(&ui(&snap.app.name, &body));
        }
        if hits.len() > limit {
            let _ = writeln!(
                out,
                "{} more; narrow with role/id or raise limit",
                hits.len() - limit
            );
        }
        self.show_flat((snap.app.pid, snap.window.cg_window_id), &flat, &printed);
        drop(flat);
        self.remember_owned(&app, snap);
        Ok(Output::text(out))
    }

    pub(crate) fn zoom(&mut self, a: &Value) -> McpResult<Output> {
        let app = need_app(a)?;
        let (x, y, w, h) = match (f64_arg(a, "x"), f64_arg(a, "y"), f64_arg(a, "w"), f64_arg(a, "h")) {
            (Some(x), Some(y), Some(w), Some(h)) if w > 0.0 && h > 0.0 => (x, y, w, h),
            _ => return Err(McpError::invalid("zoom needs x, y, w, h > 0")),
        };
        let mut sel = self.sel(&app, a);
        let rect = match str_arg(a, "capture") {
            Some(cid) => {
                let c = self
                    .caps
                    .get(cid)
                    .ok_or_else(|| McpError::invalid(format!("unknown capture id {cid:?}")))?
                    .clone();
                sel = WindowSel {
                    id: Some(c.window_id),
                    title: None,
                    pid: Some(c.pid),
                };
                Rect::new(
                    c.origin.x + x / c.px_per_pt,
                    c.origin.y + y / c.px_per_pt,
                    w / c.px_per_pt,
                    h / c.px_per_pt,
                )
            }
            None => Rect::new(x, y, w, h),
        };
        let scale = f64_arg(a, "scale").unwrap_or(2.0).clamp(0.5, 6.0);
        let p = CaptureParams {
            target: app.clone(),
            window: sel,
            rect: Some(rect),
            max_dim: Some(DEFAULT_MAX_DIM),
            scale: Some(scale),
            format: ImageFormat::Jpeg,
            quality: Some(0.85),
            tile_hashes: false,
            marks: vec![],
        };
        let c: CaptureResult = self.call(method::CAPTURE, &p)?;
        let pid = self.pid_of(&app, c.window.cg_window_id);
        let id = self.new_cap(&app, &c, pid);
        Ok(Output::text(Self::cap_line(&id, &c)).image(&c))
    }

    // ---------- act ----------

    /// `state mode=image marks=true` (decision 0003 §6): number the interactive AX elements
    /// and, in custom-drawn regions and pop-ups, the OCR lines; draw the numbers on the image;
    /// list them in a legend. `{mark: n}` in an act resolves to the element (index plus
    /// fingerprint) or to the text again, found inside its box at act time.
    fn marked_image(
        &mut self,
        app: &str,
        sel: WindowSel,
        rect: Option<Rect>,
        max_dim: u32,
    ) -> McpResult<Output> {
        let snap = self.tree(app, sel, false)?;
        let key = (snap.app.pid, snap.window.cg_window_id);
        let wsel = WindowSel {
            id: Some(key.1),
            title: None,
            pid: Some(key.0),
        };
        let (ww, wh) = (snap.window.frame.w, snap.window.frame.h);
        let view = rect.unwrap_or(Rect::new(0.0, 0.0, ww, wh));
        let visible = |r: &Rect| {
            r.w >= 6.0
                && r.h >= 6.0
                && r.x < view.x + view.w
                && r.y < view.y + view.h
                && r.x + r.w > view.x
                && r.y + r.h > view.y
        };
        let mut boxes: Vec<MarkBox> = Vec::new();
        let mut refs: Vec<Mark> = Vec::new();
        let mut legend = String::new();
        let mut printed = Vec::new();
        {
            let flat = flatten(&snap.root);
            for f in flat.iter().skip(1) {
                let n = f.node;
                let Some(r) = n.frame else { continue };
                if !n.enabled
                    || !visible(&r)
                    || !(n.settable || n.meaningful_action_strs().any(|a| a != "Raise"))
                {
                    continue;
                }
                if boxes.len() >= MAX_AX_MARKS {
                    break;
                }
                let k = boxes.len() as u32 + 1;
                boxes.push(MarkBox {
                    n: k,
                    rect: r,
                    ocr: false,
                });
                refs.push(Mark::Ax(f.index));
                printed.push(f.index);
                let _ = writeln!(legend, "{k} [{}] {}", f.index, describe(n));
            }
            self.show_flat(key, &flat, &printed);
        }
        let mut ocr_count = 0;
        if !snap.custom.is_empty() || !snap.popups.is_empty() {
            let r: OcrResult = self.call(
                method::OCR,
                &OcrParams {
                    target: app.to_string(),
                    window: wsel.clone(),
                    rect: None,
                    upscale: None,
                    fast: false,
                    regions: true,
                },
            )?;
            for l in &r.lines {
                let (cx, cy) = l.frame.center();
                let in_region = snap
                    .custom
                    .iter()
                    .any(|g| cx >= g.x && cx < g.x + g.w && cy >= g.y && cy < g.y + g.h);
                if !(l.popup.is_some() || in_region) || !visible(&l.frame) || l.text.trim().is_empty() {
                    continue;
                }
                if ocr_count >= MAX_OCR_MARKS {
                    break;
                }
                ocr_count += 1;
                let k = boxes.len() as u32 + 1;
                boxes.push(MarkBox {
                    n: k,
                    rect: l.frame,
                    ocr: true,
                });
                refs.push(Mark::Ocr(l.text.clone(), l.frame));
                let pop = l.popup.map(|p| format!(" (pop-up {p})")).unwrap_or_default();
                let _ = writeln!(
                    legend,
                    "{k} ocr {:?}{pop}",
                    axle_core::serialize::clip(&l.text, 60)
                );
            }
        }
        let p = CaptureParams {
            target: app.to_string(),
            window: wsel,
            rect,
            max_dim: Some(max_dim),
            scale: None,
            format: ImageFormat::Jpeg,
            quality: Some(0.8),
            tile_hashes: false,
            marks: boxes,
        };
        let c: CaptureResult = self.call(method::CAPTURE, &p)?;
        let id = self.new_cap(app, &c, key.0);
        let app_name = snap.app.name.clone();
        self.remember_owned(app, snap);
        let n = refs.len();
        self.marks.insert(key, refs);
        let head = format!(
            "{}\n{n} marks ({} AX in blue, {ocr_count} OCR in orange); act on one with {{mark: n}} (resolved again at act time, never as pixels)\n",
            Self::cap_line(&id, &c),
            n - ocr_count
        );
        Ok(Output::text(head + &ui(&app_name, &legend)).image(&c))
    }

    pub(crate) fn act(&mut self, a: &Value) -> McpResult<Output> {
        let app = need_app(a)?;
        let raw = a
            .get("steps")
            .and_then(Value::as_array)
            .ok_or_else(|| McpError::invalid("`steps` must be an array"))?;
        if raw.is_empty() {
            return Err(McpError::invalid("`steps` is empty"));
        }
        let raw = &self.translate_marks(&app, a, raw)?;
        // Index targets refer to the snapshot the model saw; captures to their window. Bind to
        // that window. Otherwise act on the window the model names, or the focused one.
        let uses_index = raw.iter().any(|s| {
            s.get("index").is_some()
                || s.get("path")
                    .and_then(Value::as_array)
                    .is_some_and(|p| p.iter().any(|t| t.get("index").is_some()))
        });
        let cap_ids: Vec<String> = raw
            .iter()
            .flat_map(|s| {
                std::iter::once(s).chain(s.get("path").and_then(Value::as_array).into_iter().flatten())
            })
            .filter_map(|t| str_arg(t, "capture").map(str::to_string))
            .collect();
        // Without indices or captures: the window named, else the one the model last saw.
        let mut sel = self.sel(&app, a);
        let implicit = window_sel(a).is_none();
        let mut shown: Option<Shown> = None;
        let mut pre_key: Option<Key> = None;
        if uses_index {
            let k = self.key_for(&app, a).ok_or_else(|| {
                McpError::invalid("index targets need a state (or find/act) of this window first")
            })?;
            shown = Some(self.shown.get(&k).cloned().unwrap_or_default());
            pre_key = Some(k);
            sel = WindowSel {
                id: Some(k.1),
                title: None,
                pid: Some(k.0),
            };
        }
        if let Some(cid) = cap_ids.first() {
            let c = self
                .caps
                .get(cid)
                .ok_or_else(|| McpError::invalid(format!("unknown capture id {cid:?}")))?;
            if uses_index && sel.id != Some(c.window_id) {
                return Err(McpError::invalid(format!(
                    "capture {cid} is of window {}, but the indices refer to window {:?}",
                    c.window_id, sel.id
                )));
            }
            if cap_ids
                .iter()
                .any(|x| self.caps.get(x).map(|y| y.window_id) != Some(c.window_id))
            {
                return Err(McpError::invalid(
                    "all captures in one act must be of the same window",
                ));
            }
            sel = WindowSel {
                id: Some(c.window_id),
                title: None,
                pid: Some(c.pid),
            };
        }
        let steps: Vec<Step> = raw
            .iter()
            .enumerate()
            .map(|(i, s)| {
                self.step(s, shown.as_ref())
                    .map_err(|e| McpError::invalid(format!("step {}: {e}", i + 1)))
            })
            .collect::<McpResult<_>>()?;
        let observe = str_arg(a, "observe").unwrap_or("diff");
        let bound = uses_index || !cap_ids.is_empty();
        let sel_id = sel.id.unwrap_or(0);
        let execution_policy = match str_arg(a, "execution_policy") {
            Some(s) => Some(axle_core::execution::ExecutionPolicy::parse(s).ok_or_else(|| {
                McpError::invalid(format!("unknown execution_policy {s:?}: expected strict_background, background, or foreground_explicit"))
            })?),
            None => None,
        };
        let p = ActParams {
            target: app.clone(),
            window: sel,
            steps,
            settle: Settle::default(),
            snapshot_after: matches!(observe, "diff" | "tree"),
            prompt_timeout_ms: u64_arg(a, "prompt_timeout_ms"),
            execution_policy,
        };
        let r: ActResult = match self.call::<_, ActResult>(method::ACT, &p) {
            // The window last seen is gone and nothing in the batch depends on it: the agent
            // refused before running any step, so retrying on the focused window is safe.
            Err(e) if e.is_code(codes::WINDOW_GONE) && implicit && !bound => self.call(
                method::ACT,
                &ActParams {
                    window: WindowSel::default(),
                    ..p
                },
            )?,
            r => r?,
        };
        let mut out = String::new();
        let name = match &r.snapshot {
            Some(s) => s.app.name.clone(),
            None => self.app_name(&app, sel_id),
        };
        if r.stopped_at.is_none() && r.results.iter().all(|s| s.ok) {
            let pre_snap = pre_key.and_then(|k| self.cache.get(&k));
            let known = r
                .snapshot
                .as_ref()
                .or(pre_snap)
                .or_else(|| self.cache.values().find(|s| s.window.cg_window_id == sel_id));
            let window = known.map(|s| s.window.title.clone()).unwrap_or_default();
            // A pid does not outlive the process: a replay names the app by bundle id, else name.
            let stable_app = if app.chars().all(|c| c.is_ascii_digit()) {
                known
                    .and_then(|s| s.app.bundle_id.clone())
                    .unwrap_or_else(|| name.clone())
            } else {
                app.clone()
            };
            self.record(&stable_app, &name, &window, raw, pre_key, shown.as_ref());
        }
        for (i, s) in r.results.iter().enumerate() {
            out.push_str(&step_line(i, s));
            if let Some(t) = &s.text {
                out.push_str(&ui(&name, t));
            }
        }
        if let Some(k) = r.stopped_at {
            if k + 1 < raw.len() {
                let _ = writeln!(out, "steps {}..{} did not run", k + 2, raw.len());
            }
        }
        let _ = writeln!(
            out,
            "settled in {} ms ({} events{}) · total {} ms",
            r.settle.waited_ms,
            r.settle.events,
            if r.settle.capped {
                ", still busy at the cap"
            } else {
                ""
            },
            r.total_ms
        );
        if !r.test_valid || r.interrupted_step.is_some() {
            let _ = writeln!(
                out,
                "integrity={} outcome={} test_valid={}",
                r.integrity.as_str(),
                r.outcome.as_str(),
                r.test_valid
            );
            if let Some(int) = &r.interrupted_step {
                let _ = writeln!(
                    out,
                    "interrupted step {} ({}) phase={:?} effect={:?} retry_safe={}",
                    int.index + 1,
                    int.op,
                    int.phase,
                    int.effect,
                    int.retry_safe
                );
            }
        }
        if let Some(px) = &r.pixels {
            out.push_str(&pixels_line(px));
        }
        for w in &r.new_windows {
            let followed = r
                .snapshot
                .as_ref()
                .is_some_and(|s| s.window.cg_window_id == w.cg_window_id);
            let _ = writeln!(
                out,
                "new window {} {:?}{}",
                w.cg_window_id,
                outside(&w.title),
                if followed {
                    ": shown below, and later calls without a window go to it"
                } else {
                    " (not shown: state {window: id} to look at it)"
                }
            );
        }
        // With a snapshot, the tree or diff below names the pop-ups.
        if let (None, Some(l)) = (&r.snapshot, popup_line(&r.popups)) {
            out.push_str(&l);
        }
        let mut output = Output {
            content: vec![],
            is_error: r.stopped_at.is_some(),
        };
        let mut img = None;
        match observe {
            "image" => {
                let (line, c) = self.after_image(&app)?;
                out.push_str(&line);
                img = Some(c);
            }
            "none" => {}
            _ => {
                if let Some(snap) = r.snapshot {
                    let key = (snap.app.pid, snap.window.cg_window_id);
                    let new_flat = flatten(&snap.root);
                    let mut refresh = vec![];
                    let (text, printed) = match (observe, self.cache.get(&key)) {
                        ("diff", Some(old)) => {
                            let (d, tokens, p, r) = diff_text_flat(old, &snap, &new_flat);
                            if tokens <= DIFF_TOKEN_LIMIT {
                                refresh = r;
                                (d, p)
                            } else {
                                let (t, p) = tree_text_flat(&snap, &new_flat, None, None, FIRST_LOOK)?;
                                (
                                    format!("(diff too long: ~{tokens} tokens; showing the tree)\n{t}"),
                                    p,
                                )
                            }
                        }
                        ("tree", _) => tree_text_flat(&snap, &new_flat, None, None, FULL)?,
                        _ => tree_text_flat(&snap, &new_flat, None, None, FIRST_LOOK)?,
                    };
                    out.push_str(&text);
                    self.show_flat(key, &new_flat, &printed);
                    self.refresh_known_flat(key, &new_flat, &refresh);
                    drop(new_flat);
                    self.remember_owned(&app, snap);
                }
            }
        }
        if let Some(c) = img {
            output = output.image(&c);
        }
        output.content.insert(0, json!({"type": "text", "text": out}));
        Ok(output)
    }

    pub(crate) fn run(&mut self, a: &Value) -> McpResult<Output> {
        let list_mode = bool_arg(a, "list");
        let given = ["code", "script", "save"]
            .iter()
            .filter(|k| a.get(**k).is_some_and(|v| !v.is_null()))
            .count()
            + usize::from(list_mode);
        if given != 1 {
            return Err(McpError::invalid("run takes exactly one of code (a script), script (a saved replay's name), save (a name for this session's recording), or list: true"));
        }
        if list_mode {
            let filter = str_arg(a, "app");
            let dir = paths::recordings_dir();
            let recs = record::list_recordings(&dir, filter);
            if recs.is_empty() {
                let suffix = filter.map(|f| format!(" matching {f:?}")).unwrap_or_default();
                return Ok(Output::text(format!(
                    "no saved recordings{suffix} in {}",
                    dir.display()
                )));
            }
            let mut text = format!("saved recordings ({}) in {}:\n", recs.len(), dir.display());
            for r in recs {
                let app_part = if r.app.is_empty() {
                    String::new()
                } else {
                    format!(" [{}]", r.app)
                };
                let args_part = if r.params.is_empty() {
                    String::new()
                } else {
                    format!(" args=({})", r.params.join(", "))
                };
                let desc_part = if r.description.is_empty() {
                    String::new()
                } else {
                    format!(" - {}", r.description)
                };
                let _ = writeln!(text, "- {}{app_part}{args_part}{desc_part}", r.name);
            }
            return Ok(Output::text(text.trim_end().to_string()));
        }
        if let Some(name) = str_arg(a, "save") {
            return self.save(a, name);
        }
        let app = need_app(a)?;
        let (code, what) = match str_arg(a, "script") {
            Some(name) => {
                if !axle_core::workflow::valid_slug(name) {
                    return Err(McpError::invalid(format!(
                        "bad replay name {:?}: lowercase letters, digits, - and _, at most 40",
                        outside(name)
                    )));
                }
                let f = paths::recordings_dir().join(name).join("replay.js");
                let code = std::fs::read_to_string(&f).map_err(|_| {
                    McpError::invalid(format!("no saved replay {name:?} (looked for {})", f.display()))
                })?;
                (code, format!("replay {name}"))
            }
            None => (
                str_arg(a, "code")
                    .ok_or_else(|| McpError::invalid("`code` must be a string"))?
                    .to_string(),
                "script".to_string(),
            ),
        };
        let args = match a.get("args") {
            None | Some(Value::Null) => json!({}),
            Some(v @ Value::Object(_)) => v.clone(),
            Some(_) => return Err(McpError::invalid("`args` must be an object")),
        };
        let caps = script::Caps::new(u64_arg(a, "max_steps"), u64_arg(a, "timeout_ms"));
        let observe = str_arg(a, "observe").unwrap_or("diff").to_string();
        let sel = self.sel(&app, a);
        // The kill switch for the whole script: Esc and `axle stop` set the agent's script flag.
        let lease_ms = caps.timeout.as_millis() as u64 + 5_000;
        let _: ScriptResult = self
            .call(
                method::SCRIPT,
                &ScriptParams {
                    op: "begin".into(),
                    app: Some(app.clone()),
                    lease_ms,
                },
            )
            .map_err(|e| {
                McpError::invalid(format!(
                    "could not arm the kill switch: {e} (an older agent? tools/build-app.sh --restart)"
                ))
            })?;
        let run_policy = match str_arg(a, "execution_policy") {
            Some(s) => Some(axle_core::execution::ExecutionPolicy::parse(s).ok_or_else(|| {
                McpError::invalid(format!("unknown execution_policy {s:?}: expected strict_background, background, or foreground_explicit"))
            })?),
            None => None,
        };
        let policy_lock = run_policy.map(axle_core::execution::ExecutionPolicyLock::new);
        let host = Rc::new(RefCell::new(RunHost {
            server: std::mem::take(self),
            app: app.clone(),
            sel: sel.clone(),
            last_key: None,
            shown: HashMap::new(),
            lease_ms,
            lost: None,
            policy_lock,
        }));
        let o = script::run(host.clone(), &code, &args, caps);
        let (last_key, lost) = {
            let mut h = host.borrow_mut();
            *self = std::mem::take(&mut h.server);
            (h.last_key, h.lost.take())
        };
        let end: ScriptResult = self
            .call(
                method::SCRIPT,
                &ScriptParams {
                    op: "end".into(),
                    app: None,
                    lease_ms: 0,
                },
            )
            .unwrap_or(ScriptResult {
                stopped: false,
                armed: false,
                esc_available: false,
            });
        let ended = o.end.clone();
        log(&format!(
            "run {what}: {} · {} acts {} steps {} calls · {} ms",
            ended.describe(),
            o.acts,
            o.steps,
            o.calls,
            o.ms
        ));
        let how = match (&ended, &lost) {
            (script::End::Stopped, Some(why)) => {
                format!("aborted: the kill switch was lost ({why}), so nothing more ran")
            }
            _ => ended.describe(),
        };
        let mut out = format!(
            "run {what}: {how} · {} act(s), {} step(s), {} find/read/ocr call(s) · {} ms\n",
            o.acts, o.steps, o.calls, o.ms
        );
        if end.stopped && ended == script::End::Returned {
            out.push_str("(an Esc or `axle stop` came in as the script ended)\n");
        }
        let mut body = String::new();
        for l in &o.logs {
            let _ = writeln!(body, "log: {l}");
        }
        if o.dropped_logs > 0 {
            let _ = writeln!(
                body,
                "({} more log lines dropped; at most {})",
                o.dropped_logs,
                script::MAX_LOGS
            );
        }
        if let script::End::Error(m) = &ended {
            let _ = writeln!(body, "error: {m}");
        }
        if let Some(v) = &o.value {
            let _ = writeln!(body, "return: {v}");
        }
        let name = self.app_name(&app, last_key.map_or(sel.id.unwrap_or(0), |k| k.1));
        if !body.is_empty() {
            out.push_str(&ui(&name, &body));
        }
        let wsel = last_key.map_or(sel, |k| WindowSel {
            id: Some(k.1),
            title: None,
            pid: Some(k.0),
        });
        // Nothing acted, so nothing to diff.
        let observe = if o.acts == 0 { "none".to_string() } else { observe };
        match self.observe_window(&app, wsel, &observe) {
            Ok(t) => out.push_str(&t),
            Err(e) => {
                let _ = writeln!(out, "(could not look at the window afterwards: {e})");
            }
        }
        Ok(Output {
            content: vec![json!({"type": "text", "text": out})],
            is_error: ended != script::End::Returned,
        })
    }

    fn save(&mut self, a: &Value, name: &str) -> McpResult<Output> {
        if !axle_core::workflow::valid_slug(name) {
            return Err(McpError::invalid(format!("bad name {:?}: lowercase letters, digits, - and _, starting with a letter or digit, at most 40", outside(name))));
        }
        let desc = str_arg(a, "description")
            .map(str::trim)
            .filter(|d| !d.is_empty())
            .ok_or_else(|| {
                McpError::invalid("save needs a description: one line saying what the replay does")
            })?;
        let from = u64_arg(a, "from").unwrap_or(1) as usize;
        let app = str_arg(a, "app").map(str::to_lowercase);
        let mut bs: Vec<record::Batch> = self
            .recording
            .iter()
            .filter(|b| b.n >= from)
            .filter(|b| {
                app.as_ref()
                    .is_none_or(|x| b.app.to_lowercase() == *x || b.app_name.to_lowercase() == *x)
            })
            .cloned()
            .collect();
        if bs.is_empty() {
            return Err(McpError::invalid(format!(
                "nothing to save: {} successful act batch(es) recorded this session{}",
                self.recorded,
                if from > 1 || app.is_some() {
                    ", none matching from/app"
                } else {
                    ""
                }
            )));
        }
        let mut apps: Vec<&str> = bs.iter().map(|b| b.app_name.as_str()).collect();
        apps.dedup();
        if apps.len() > 1 {
            return Err(McpError::invalid(format!(
                "the recording spans several apps ({}); pass app (and from) to save one",
                apps.iter().map(|x| outside(x)).collect::<Vec<_>>().join(", ")
            )));
        }
        record::renumber(&mut bs);
        let dir = paths::recordings_dir().join(name);
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&dir)
                .map_err(|e| McpError::invalid(format!("could not create {}: {e}", dir.display())))?;
        }
        let write = |f: &str, body: String| {
            std::fs::write(dir.join(f), body).map_err(|e| {
                McpError::invalid(format!("could not write {}: {e}", dir.join(f).display()))
            })
        };
        write("replay.js", record::replay_js(name, desc, &bs))?;
        write("SKILL.md", record::skill_md(name, desc, &bs))?;
        write(
            "recording.json",
            serde_json::to_string_pretty(&bs).unwrap_or_default(),
        )?;
        let steps: usize = bs.iter().map(|b| b.steps.len()).sum();
        let params: Vec<&record::Param> = bs.iter().flat_map(|b| &b.params).collect();
        let fragile: Vec<&String> = bs.iter().flat_map(|b| &b.fragile).collect();
        let app_id = record::data(&bs[0].app, 60);
        let mut out = format!(
            "saved replay {name:?}: {} batch(es), {steps} step(s), acts #{}..#{} → {}\n",
            bs.len(),
            bs.first().map_or(0, |b| b.n),
            bs.last().map_or(0, |b| b.n),
            dir.display()
        );
        if params.is_empty() {
            out.push_str("parameters: none\n");
        } else {
            let _ = writeln!(
                out,
                "parameters (typed text is not stored): {}",
                params
                    .iter()
                    .map(|p| format!("{} ({}, {} chars)", p.name, p.op, p.len))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        // The app's name and the fragile targets are app text: inside <ui-data>.
        let args = if params.is_empty() {
            String::new()
        } else {
            format!(
                ", \"args\": {{{}}}",
                params
                    .iter()
                    .map(|p| format!("\"{}\": \"...\"", p.name))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        let mut body = format!(
            "app: {}\nrun it: run {{\"app\": {}, \"script\": \"{name}\"{args}}}\n",
            json!(app_id),
            json!(app_id)
        );
        for f in &fragile {
            let _ = writeln!(body, "fragile: {}", record::data(f, 160));
        }
        out.push_str(&ui(&bs[0].app_name, &body));
        let _ = writeln!(out, "to install it as an agent skill, copy the folder into your MCP client's skills directory, e.g.: cp -R '{}' <skills-dir>/axle-{name}", dir.display());
        Ok(Output::text(out))
    }
}

/// Resolve and confine an MCP `diff_out` path strictly inside `std::env::temp_dir()`.
/// Rejects `..` traversal, absolute paths outside temp dir, and pre-existing symlink escapes.
fn resolve_mcp_diff_out(raw: &str) -> McpResult<PathBuf> {
    let temp_root = std::fs::canonicalize(std::env::temp_dir())
        .map_err(|e| McpError::invalid(format!("could not resolve system temp dir: {e}")))?;

    if raw == "auto" {
        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        return Ok(temp_root.join(format!("axle-visual-diff-{}-{ms}.png", std::process::id())));
    }

    let input = Path::new(raw);
    if input.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(McpError::invalid(format!(
            "diff_out must stay inside temp dir ({}); '..' traversal is not allowed",
            temp_root.display()
        )));
    }

    let candidate = if input.is_absolute() {
        input.to_path_buf()
    } else {
        temp_root.join(input)
    };

    if candidate.file_name().is_none() {
        return Err(McpError::invalid("diff_out must name a file path"));
    }

    // Walk up until we find an existing ancestor, canonicalize it, and verify containment.
    let mut missing_tail = Vec::new();
    let mut cur = candidate.as_path();
    let canon_ancestor = loop {
        if cur.exists() {
            break std::fs::canonicalize(cur).map_err(|e| {
                McpError::invalid(format!("diff_out ancestor could not be resolved: {e}"))
            })?;
        }
        let Some(name) = cur.file_name() else {
            return Err(McpError::invalid(format!(
                "diff_out must be inside temp dir ({})",
                temp_root.display()
            )));
        };
        missing_tail.push(name.to_os_string());
        cur = cur.parent().ok_or_else(|| {
            McpError::invalid(format!(
                "diff_out must be inside temp dir ({})",
                temp_root.display()
            ))
        })?;
    };

    if !canon_ancestor.starts_with(&temp_root) {
        return Err(McpError::invalid(format!(
            "diff_out must be inside temp dir ({})",
            temp_root.display()
        )));
    }

    // Reject a pre-existing symlink at the target path (even if dangling) to prevent escapes.
    if let Ok(meta) = std::fs::symlink_metadata(&candidate) {
        if meta.file_type().is_symlink() {
            return Err(McpError::invalid("diff_out cannot write through a symlink"));
        }
    }

    let mut resolved = canon_ancestor;
    for part in missing_tail.into_iter().rev() {
        resolved.push(part);
    }

    if resolved == temp_root || !resolved.starts_with(&temp_root) {
        return Err(McpError::invalid(format!(
            "diff_out must name a file inside temp dir ({})",
            temp_root.display()
        )));
    }

    Ok(resolved)
}
