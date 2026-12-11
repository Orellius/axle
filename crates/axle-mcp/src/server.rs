//! MCP `Server` state, snapshot/capture cache, and agent RPC transport helpers.

use std::collections::hash_map::Entry;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axle_core::query::norm_role;
use axle_core::{flatten, Fingerprint, Flat, Rect};
use axle_proto::{
    codes, method, paths, CaptureParams, CaptureResult, Client, ClientError, ImageFormat, Settle,
    Snapshot, TreeParams, WindowSel,
};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Value};

use crate::format::{
    diff_text_flat, outside, tree_text_flat, DIFF_TOKEN_LIMIT, FIRST_LOOK, FULL, RUN_TRAIL,
};
use crate::jobs;
use crate::parse::{window_sel, window_sel_is_implicit, McpError, McpResult};
use crate::protocol::log;
use crate::record;

pub(crate) const DEFAULT_MAX_DIM: u32 = 1568;
/// At most this many recorded batches are kept (the oldest go first).
pub(crate) const MAX_RECORDED: usize = 200;

/// What a tool call returns: MCP content blocks.
#[derive(Debug, Default)]
pub struct Output {
    pub content: Vec<Value>,
    pub is_error: bool,
}

impl Output {
    pub(crate) fn text(s: String) -> Output {
        Output {
            content: vec![json!({"type": "text", "text": s})],
            is_error: false,
        }
    }
    pub(crate) fn error(s: String) -> Output {
        Output {
            content: vec![json!({"type": "text", "text": s})],
            is_error: true,
        }
    }
    pub(crate) fn image(mut self, c: &CaptureResult) -> Output {
        self.content
            .push(json!({"type": "image", "data": c.data_b64, "mimeType": c.mime}));
        self
    }
    /// All text blocks joined (for the CLI and tests).
    pub fn joined_text(&self) -> String {
        self.content
            .iter()
            .filter_map(|c| c.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// A capture the model saw: maps its pixels back to window points.
#[derive(Clone, Debug)]
pub(crate) struct Cap {
    pub(crate) pid: i32,
    pub(crate) window_id: u32,
    /// Window-point rect the image covers.
    pub(crate) origin: Rect,
    pub(crate) px_per_pt: f64,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

pub(crate) type Key = (i32, u32);

/// What a set-of-marks number stands for; resolved again at act time, never as pixels.
#[derive(Clone, Debug)]
pub(crate) enum Mark {
    /// An AX element (its index was also recorded as shown, with its fingerprint).
    Ax(usize),
    /// An OCR line: its text, searched again inside its box (plus a margin).
    Ocr(String, Rect),
}

/// At most this many marks of each kind on one image.
pub(crate) const MAX_AX_MARKS: usize = 80;
pub(crate) const MAX_OCR_MARKS: usize = 60;
/// Index → fingerprint, as last shown to the model for one window.
pub(crate) type Shown = HashMap<usize, Fingerprint>;

#[derive(Default)]
pub struct Server {
    pub(crate) client: Option<Client>,
    /// The last snapshot the model saw, per (pid, window id).
    pub(crate) cache: HashMap<Key, Snapshot>,
    /// The window the model last saw, per app key as typed (lowercase) and per pid.
    pub(crate) last: HashMap<String, Key>,
    /// What each index meant when it was last printed to the model (tree lines, diff lines,
    /// find hits). Index targets carry these fingerprints, so an index the model learned
    /// earlier still names the element it saw, even after later looks renumbered the tree.
    pub(crate) shown: HashMap<Key, Shown>,
    pub(crate) caps: HashMap<String, Cap>,
    pub(crate) next_cap: u32,
    /// The marks last drawn on an image of each window (mark n = entry n-1).
    pub(crate) marks: HashMap<Key, Vec<Mark>>,
    /// The session's successful act batches in stable form (for `run {save}`), and how many
    /// succeeded so far (a batch's number).
    pub(crate) recording: Vec<record::Batch>,
    pub(crate) recorded: usize,
    pub(crate) jobs: Arc<jobs::JobRegistry>,
}

impl Server {
    pub fn new() -> Server {
        Server::default()
    }

    pub fn jobs(&self) -> Arc<jobs::JobRegistry> {
        Arc::clone(&self.jobs)
    }

    pub fn set_status_notifier(&self, notifier: jobs::StatusNotifier) {
        self.jobs.set_status_notifier(notifier);
    }

    pub fn clear_status_notifier(&self) {
        self.jobs.clear_status_notifier();
    }

    /// Connect, waiting up to ~3 s for the agent's socket: launchd restarts the agent after a
    /// crash or an update, and nothing has been sent yet, so waiting is safe for any method.
    pub(crate) fn connect(&mut self) -> McpResult<&mut Client> {
        if self.client.is_none() {
            let mut tries = 0;
            let c = loop {
                match Client::connect(&paths::socket(), Duration::from_secs(120)) {
                    Ok(c) => break c,
                    Err(_) if tries < 15 => {
                        tries += 1;
                        std::thread::sleep(Duration::from_millis(200));
                    }
                    Err(e) => return Err(McpError::from(e)),
                }
            };
            self.client = Some(c);
        }
        Ok(self.client.as_mut().unwrap())
    }

    /// Call the agent. A request that never went out (the connection died with an agent
    /// restart) is retried on a new connection, whatever the method. After it went out,
    /// read-only methods retry once; `act` and `open` never do, since they may already have run.
    pub(crate) fn call<P: Serialize, T: DeserializeOwned>(&mut self, m: &str, p: &P) -> McpResult<T> {
        let retry = m != method::ACT && m != method::OPEN;
        for attempt in 0..2 {
            let r = self.connect()?.call(m, p);
            match r {
                Err(ClientError::NotSent(_)) if attempt == 0 => {
                    self.client = None;
                    continue;
                }
                Err(ClientError::Io(_)) | Err(ClientError::Protocol(_)) => {
                    self.client = None;
                    if retry && attempt == 0 {
                        continue;
                    }
                    return Err(r.err().map(McpError::from).unwrap());
                }
                other => return other.map_err(McpError::from),
            }
        }
        Err(McpError::invalid("unreachable"))
    }

    /// The selector for a call: the model's `window`, else the window it last saw of this app
    /// (bound to that pid), else the focused window.
    pub(crate) fn sel(&self, app: &str, a: &Value) -> WindowSel {
        if let Some(s) = window_sel(a) {
            return s;
        }
        match self.last.get(&app.to_lowercase()) {
            Some(&(pid, id)) => WindowSel {
                id: Some(id),
                title: None,
                pid: Some(pid),
            },
            None => WindowSel::default(),
        }
    }

    /// Record what the printed indices mean in this snapshot, reusing an already-flattened tree.
    pub(crate) fn show_flat(&mut self, key: Key, flat: &[Flat<'_>], printed: &[usize]) {
        if printed.is_empty() {
            return;
        }
        let m = self.shown.entry(key).or_default();
        for &i in printed {
            if let Some(fp) = Fingerprint::of(flat, i) {
                m.insert(i, fp);
            }
        }
    }

    /// Record what the printed indices mean in this snapshot.
    #[cfg(test)]
    pub(crate) fn show(&mut self, s: &Snapshot, printed: &[usize]) {
        let flat = flatten(&s.root);
        self.show_flat((s.app.pid, s.window.cg_window_id), &flat, printed);
    }

    /// Refresh the fingerprints of indices the model already holds (never adds one).
    pub(crate) fn refresh_known_flat(&mut self, key: Key, flat: &[Flat<'_>], indices: &[usize]) {
        if indices.is_empty() {
            return;
        }
        let Some(m) = self.shown.get_mut(&key) else { return };
        for &i in indices {
            if let Entry::Occupied(mut e) = m.entry(i) {
                if let Some(fp) = Fingerprint::of(flat, i) {
                    e.insert(fp);
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn refresh_known(&mut self, s: &Snapshot, indices: &[usize]) {
        let flat = flatten(&s.root);
        self.refresh_known_flat((s.app.pid, s.window.cg_window_id), &flat, indices);
    }

    /// The cached window an explicit `window` argument names, else the last one seen.
    pub(crate) fn key_for(&self, app: &str, a: &Value) -> Option<Key> {
        match window_sel(a) {
            Some(WindowSel { id: Some(id), .. }) => self.cache.keys().find(|k| k.1 == id).copied(),
            Some(WindowSel { title: Some(t), .. }) => {
                let t = t.to_lowercase();
                let title = |s: &Snapshot| s.window.title.to_lowercase();
                self.cache
                    .iter()
                    .find(|(_, s)| title(s) == t)
                    .or_else(|| self.cache.iter().find(|(_, s)| title(s).starts_with(&t)))
                    .or_else(|| self.cache.iter().find(|(_, s)| title(s).contains(&t)))
                    .map(|(k, _)| *k)
            }
            _ => self.last.get(&app.to_lowercase()).copied(),
        }
    }

    pub(crate) fn remember_owned(&mut self, app: &str, s: Snapshot) {
        let k = (s.app.pid, s.window.cg_window_id);
        self.last.insert(app.to_lowercase(), k);
        self.last.insert(s.app.pid.to_string(), k);
        self.cache.insert(k, s);
    }

    #[cfg(test)]
    pub(crate) fn remember(&mut self, app: &str, s: &Snapshot) {
        self.remember_owned(app, s.clone());
    }

    pub(crate) fn tree(&mut self, app: &str, sel: WindowSel, settle: bool) -> McpResult<Snapshot> {
        let p = TreeParams {
            target: app.into(),
            window: sel.clone(),
            max_nodes: None,
            max_depth: None,
            settle: settle.then(Settle::default),
        };
        match self.call::<_, Snapshot>(method::TREE, &p) {
            // The window last seen closed: fall back to the focused one.
            Err(e)
                if sel.id.is_some() && e.is_code(codes::WINDOW_GONE) && window_sel_is_implicit(&sel) =>
            {
                let p = TreeParams {
                    window: WindowSel::default(),
                    ..p
                };
                self.call(method::TREE, &p)
            }
            r => r,
        }
    }

    /// The model looked at this window (an image or OCR, no tree): later calls without
    /// `window` go to it.
    pub(crate) fn saw(&mut self, app: &str, pid: i32, window_id: u32) {
        if pid > 0 && window_id > 0 {
            self.last.insert(app.to_lowercase(), (pid, window_id));
            self.last.insert(pid.to_string(), (pid, window_id));
        }
    }

    pub(crate) fn new_cap(&mut self, app: &str, c: &CaptureResult, pid: i32) -> String {
        self.saw(app, pid, c.window.cg_window_id);
        self.next_cap += 1;
        let id = format!("c{}", self.next_cap);
        self.caps.insert(
            id.clone(),
            Cap {
                pid,
                window_id: c.window.cg_window_id,
                origin: c.origin,
                px_per_pt: c.px_per_pt,
                width: c.width,
                height: c.height,
            },
        );
        id
    }

    pub(crate) fn cap_line(id: &str, c: &CaptureResult) -> String {
        format!(
            "capture {id}: {}x{} px of window {} {:?}, covering window points @{},{},{},{} at {:.2} px/pt. Click into it with act {{x, y, capture: \"{id}\"}} (pixels).",
            c.width,
            c.height,
            c.window.cg_window_id,
            outside(&c.window.title),
            c.origin.x.round(),
            c.origin.y.round(),
            c.origin.w.round(),
            c.origin.h.round(),
            c.px_per_pt
        )
    }

    // ---------- tools ----------

    pub fn call_tool(&mut self, name: &str, args: &Value) -> Output {
        let t = Instant::now();
        let r = match name {
            "apps" => self.apps(),
            "open" => self.open(args),
            "state" => self.state(args),
            "find" => self.find(args),
            "act" => self.act(args),
            "zoom" => self.zoom(args),
            "run" => self.run(args),
            other => Err(McpError::invalid(format!("unknown tool {other:?}"))),
        };
        let out = r.unwrap_or_else(|e| Output::error(e.to_string()));
        log(&format!(
            "tool {name} {}ms{}",
            t.elapsed().as_millis(),
            if out.is_error { " error" } else { "" }
        ));
        out
    }

    pub(crate) fn app_name(&self, app: &str, window_id: u32) -> String {
        let pid = self.pid_of(app, window_id);
        self.cache
            .iter()
            .find(|(k, _)| k.1 == window_id)
            .or_else(|| self.cache.iter().find(|(k, _)| k.0 == pid))
            .map(|(_, s)| s.app.name.clone())
            .unwrap_or_else(|| app.to_string())
    }

    pub(crate) fn pid_of(&self, app: &str, window_id: u32) -> i32 {
        self.cache
            .keys()
            .find(|k| k.1 == window_id)
            .map(|k| k.0)
            .or_else(|| self.last.get(&app.to_lowercase()).map(|k| k.0))
            .or_else(|| app.parse().ok())
            .unwrap_or(0)
    }

    pub(crate) fn record(
        &mut self,
        app: &str,
        app_name: &str,
        window: &str,
        raw: &[Value],
        pre_key: Option<Key>,
        shown: Option<&Shown>,
    ) {
        let flat = pre_key.and_then(|k| self.cache.get(&k)).map(|s| flatten(&s.root));
        let index_to = |i: usize| -> Option<(serde_json::Map<String, Value>, Option<String>)> {
            let fp = shown?.get(&i)?;
            if let Some(flat) = &flat {
                if let Ok(r) = axle_core::resolve(flat, i, fp) {
                    return Some(record::stable_target(flat, r.index()));
                }
            }
            // The snapshot moved on: keep what the fingerprint says.
            let role = norm_role(&fp.role);
            let mut m = serde_json::Map::new();
            m.insert("role".into(), json!(role));
            let note = match &fp.label {
                Some(l) => {
                    m.insert("label".into(), json!(l));
                    format!(
                        "{} {:?} may match more than one element",
                        record::data(&role, 30),
                        record::data(l, 60)
                    )
                }
                None => format!("an unlabeled {}, kept as its role only", record::data(&role, 30)),
            };
            Some((m, Some(note)))
        };
        let caps = &self.caps;
        let cap_to = |cid: &str, x: f64, y: f64| {
            caps.get(cid)
                .map(|c| (c.origin.x + x / c.px_per_pt, c.origin.y + y / c.px_per_pt))
        };
        let mut next = 0;
        let res = record::stable_steps(raw, &index_to, &cap_to, &mut next);
        drop(flat);
        match res {
            Ok((steps, params, fragile)) => {
                self.recorded += 1;
                self.recording.push(record::Batch {
                    n: self.recorded,
                    app: app.to_string(),
                    app_name: app_name.to_string(),
                    window: window.to_string(),
                    steps,
                    params,
                    fragile,
                });
                if self.recording.len() > MAX_RECORDED {
                    self.recording.remove(0);
                }
            }
            Err(e) => log(&format!("not recorded: {e}")),
        }
    }

    pub(crate) fn observe_window(
        &mut self,
        app: &str,
        sel: WindowSel,
        observe: &str,
    ) -> McpResult<String> {
        if observe == "none" {
            return Ok(String::new());
        }
        let snap = self.tree(app, sel, true)?;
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
            (_, None) => tree_text_flat(&snap, &new_flat, None, None, RUN_TRAIL)?,
            _ => tree_text_flat(&snap, &new_flat, None, None, FIRST_LOOK)?,
        };
        self.show_flat(key, &new_flat, &printed);
        self.refresh_known_flat(key, &new_flat, &refresh);
        drop(new_flat);
        self.remember_owned(app, snap);
        Ok(text)
    }

    pub(crate) fn after_image(&mut self, app: &str) -> McpResult<(String, CaptureResult)> {
        let sel = self.sel(app, &json!({}));
        let p = CaptureParams {
            target: app.into(),
            window: sel,
            rect: None,
            max_dim: Some(DEFAULT_MAX_DIM),
            scale: None,
            format: ImageFormat::Jpeg,
            quality: Some(0.8),
            tile_hashes: false,
            marks: vec![],
        };
        let c: CaptureResult = self.call(method::CAPTURE, &p)?;
        let pid = self.pid_of(app, c.window.cg_window_id);
        let id = self.new_cap(app, &c, pid);
        let line = Self::cap_line(&id, &c) + "\n";
        Ok((line, c))
    }
}
