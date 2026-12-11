//! Sandboxed QuickJS `Host` implementation powering the `run` tool.

use std::collections::HashMap;
use std::time::Duration;

use axle_core::query::{self, norm_role, Spec};
use axle_core::{flatten, Fingerprint, Rect};
use axle_proto::{
    method, ActParams, ActResult, OcrParams, OcrResult, ScriptParams, ScriptResult, Settle, WindowSel,
};
use serde_json::{json, Value};

use crate::format::outside;
use crate::parse::{f64_arg, str_arg, u64_arg, McpError, McpResult};
use crate::protocol::log;
use crate::script;
use crate::server::{Key, Server, Shown};

/// What a script reaches: the server (moved in for the run), bound to one app and window.
pub(crate) struct RunHost {
    pub(crate) server: Server,
    pub(crate) app: String,
    pub(crate) sel: WindowSel,
    /// The window of the script's last `app.find`, and the indices it returned per window.
    pub(crate) last_key: Option<Key>,
    pub(crate) shown: HashMap<Key, Shown>,
    pub(crate) lease_ms: u64,
    /// Why the kill switch was lost, if it was (the script was aborted for it).
    pub(crate) lost: Option<String>,
    /// Immutable execution policy locked when the script started; child `app.act()` calls may
    /// never escalate above this lock.
    pub(crate) policy_lock: Option<axle_core::execution::ExecutionPolicyLock>,
}

fn has_target_key(steps: &[Value], k: &str) -> bool {
    steps.iter().any(|s| {
        s.get(k).is_some()
            || s.get("path")
                .and_then(Value::as_array)
                .is_some_and(|p| p.iter().any(|t| t.get(k).is_some()))
    })
}

impl RunHost {
    fn find(&mut self, arg: &Value) -> McpResult<Value> {
        let spec = Spec {
            text: str_arg(arg, "label"),
            role: str_arg(arg, "role"),
            id: str_arg(arg, "id"),
        };
        if spec.is_empty() {
            return Err(McpError::invalid("app.find needs label, role or id"));
        }
        let snap = self.server.tree(&self.app, self.sel.clone(), false)?;
        let flat = flatten(&snap.root);
        let limit = u64_arg(arg, "limit").unwrap_or(25).clamp(1, 200) as usize;
        let k = (snap.app.pid, snap.window.cg_window_id);
        let m = self.shown.entry(k).or_default();
        let mut out = vec![];
        for &(_, i) in query::rank_all(&flat, &spec).iter().take(limit) {
            if let Some(fp) = Fingerprint::of(&flat, i) {
                m.insert(i, fp);
            }
            let n = flat[i].node;
            out.push(json!({"index": i, "role": norm_role(&n.role), "label": n.label(), "value": n.value, "frame": n.frame.map(|r| json!({"x": r.x, "y": r.y, "w": r.w, "h": r.h}))}));
        }
        self.last_key = Some(k);
        Ok(Value::Array(out))
    }

    fn act(&mut self, arg: &Value, left: Duration, settle: Settle) -> McpResult<script::HostReply> {
        let raw = arg
            .as_array()
            .ok_or_else(|| McpError::invalid("app.act needs an array of steps"))?;
        if raw.is_empty() {
            return Err(McpError::invalid("app.act got no steps"));
        }
        if has_target_key(raw, "mark") || has_target_key(raw, "capture") {
            return Err(McpError::invalid("marks and capture points are not available in scripts; use index (from app.find), label/role, ocr or x,y"));
        }
        let (sel, shown) = if has_target_key(raw, "index") {
            let k = self
                .last_key
                .ok_or_else(|| McpError::invalid("index targets in a script need app.find first"))?;
            (
                WindowSel {
                    id: Some(k.1),
                    title: None,
                    pid: Some(k.0),
                },
                self.shown.get(&k).cloned(),
            )
        } else {
            (self.sel.clone(), None)
        };
        // No wait may outlive the script's deadline.
        let left_ms = left.as_millis() as u64;
        let raw: Vec<Value> = raw
            .iter()
            .map(|s| {
                let mut s = s.clone();
                match str_arg(&s, "op") {
                    Some("wait") => s["ms"] = json!(u64_arg(&s, "ms").unwrap_or(500).min(left_ms)),
                    Some("wait_for") => {
                        s["timeout_ms"] = json!(u64_arg(&s, "timeout_ms").unwrap_or(5000).min(left_ms))
                    }
                    Some("wait_for_change") => {
                        s["timeout_ms"] = json!(u64_arg(&s, "timeout_ms")
                            .unwrap_or(axle_core::watch::DEFAULT_TIMEOUT_MS)
                            .min(left_ms))
                    }
                    _ => {}
                }
                s
            })
            .collect();
        // Reject any mid-script policy escalation attempt inside step objects.
        for (i, s) in raw.iter().enumerate() {
            if let Some(req_pol) = str_arg(s, "execution_policy") {
                let parsed = axle_core::execution::ExecutionPolicy::parse(req_pol).ok_or_else(|| {
                    McpError::invalid(format!("step {}: unknown execution_policy {req_pol:?}", i + 1))
                })?;
                let effective_lock = self.policy_lock.unwrap_or_else(|| {
                    axle_core::execution::ExecutionPolicyLock::new(
                        axle_core::execution::ExecutionPolicy::StrictBackground,
                    )
                });
                effective_lock
                    .derive_child(Some(parsed))
                    .map_err(|e| McpError::invalid(e.to_string()))?;
            }
        }
        let steps = raw
            .iter()
            .enumerate()
            .map(|(i, s)| {
                self.server
                    .step(s, shown.as_ref())
                    .map_err(|e| McpError::invalid(format!("step {}: {e}", i + 1)))
            })
            .collect::<McpResult<Vec<_>>>()?;
        let p = ActParams {
            target: self.app.clone(),
            window: sel,
            steps,
            settle,
            snapshot_after: false,
            prompt_timeout_ms: Some(left_ms),
            execution_policy: self.policy_lock.map(|l| l.policy()),
        };
        let r: ActResult = self.server.call(method::ACT, &p)?;
        if r.results.iter().any(|s| {
            s.error
                .as_ref()
                .is_some_and(|e| e.code == axle_proto::codes::STOPPED)
        }) {
            return Ok(script::HostReply::Stop);
        }
        let steps: Vec<Value> = r
            .results
            .iter()
            .map(|s| {
                let mut m = serde_json::Map::new();
                m.insert("op".into(), json!(s.op));
                m.insert("ok".into(), json!(s.ok));
                if let Some(i) = s.index {
                    m.insert("index".into(), json!(i));
                }
                if let Some(x) = &s.method {
                    m.insert("method".into(), json!(x));
                }
                if !s.note.is_empty() {
                    m.insert("note".into(), json!(s.note));
                }
                if let Some(e) = &s.error {
                    m.insert("error".into(), json!(format!("{} (code {})", e.message, e.code)));
                }
                if let Some(t) = &s.text {
                    m.insert("text".into(), json!(t));
                }
                if let Some(v) = &s.verification {
                    m.insert("verification".into(), json!(v));
                }
                Value::Object(m)
            })
            .collect();
        let ok = r.stopped_at.is_none() && r.results.iter().all(|s| s.ok);
        let mut reply = json!({"ok": ok, "steps": steps});
        if !r.new_windows.is_empty() {
            reply["new_windows"] = json!(r
                .new_windows
                .iter()
                .map(|w| json!({"id": w.cg_window_id, "title": w.title}))
                .collect::<Vec<_>>());
        }
        Ok(script::HostReply::Ok(reply))
    }

    fn read(&mut self, arg: &Value, left: Duration) -> McpResult<script::HostReply> {
        let mut m = serde_json::Map::new();
        match arg.get("target") {
            Some(Value::Object(t)) => m.extend(t.clone()),
            Some(Value::Number(n)) => {
                m.insert("index".into(), Value::Number(n.clone()));
            }
            Some(Value::String(l)) => {
                m.insert("label".into(), json!(l));
            }
            _ => {
                return Err(McpError::invalid(
                    "app.read needs a target: an index, a label, or {label, role, ocr, ...}",
                ))
            }
        }
        for k in ["tail", "head"] {
            if let Some(v) = arg.get(k) {
                m.insert(k.into(), v.clone());
            }
        }
        m.insert("op".into(), json!("read"));
        // A read changes nothing, so nothing to settle afterwards.
        Ok(
            match self.act(
                &json!([m]),
                left,
                Settle {
                    quiet_ms: 0,
                    min_ms: 0,
                    cap_ms: 0,
                },
            )? {
                script::HostReply::Ok(v) => {
                    let s0 = &v["steps"][0];
                    if s0["ok"].as_bool() == Some(true) {
                        script::HostReply::Ok(json!(s0["text"].as_str().unwrap_or("")))
                    } else {
                        script::HostReply::Err(format!(
                            "read failed: {}",
                            s0["error"].as_str().unwrap_or("did not run")
                        ))
                    }
                }
                other => other,
            },
        )
    }

    fn ocr(&mut self, arg: &Value) -> McpResult<Value> {
        let rect = match (
            f64_arg(arg, "x"),
            f64_arg(arg, "y"),
            f64_arg(arg, "w"),
            f64_arg(arg, "h"),
        ) {
            (Some(x), Some(y), Some(w), Some(h)) if w > 0.0 && h > 0.0 => Some(Rect::new(x, y, w, h)),
            (None, None, None, None) => None,
            _ => {
                return Err(McpError::invalid(
                    "app.ocr takes nothing or {x, y, w, h} in window points",
                ))
            }
        };
        let sel = self.last_key.map_or(self.sel.clone(), |k| WindowSel {
            id: Some(k.1),
            title: None,
            pid: Some(k.0),
        });
        let r: OcrResult = self.server.call(
            method::OCR,
            &OcrParams {
                target: self.app.clone(),
                window: sel,
                rect,
                upscale: None,
                fast: false,
                regions: false,
            },
        )?;
        Ok(Value::Array(r.lines.iter().map(|l| json!({"text": l.text, "x": l.frame.x, "y": l.frame.y, "w": l.frame.w, "h": l.frame.h})).collect()))
    }
}

impl script::Host for RunHost {
    fn call(&mut self, name: &str, arg: Value, left: Duration) -> script::HostReply {
        let r = match name {
            "find" => self.find(&arg).map(script::HostReply::Ok),
            "act" => self.act(&arg, left, Settle::default()),
            "read" => self.read(&arg, left),
            "ocr" => self.ocr(&arg).map(script::HostReply::Ok),
            other => Err(McpError::invalid(format!("unknown app call {other:?}"))),
        };
        r.unwrap_or_else(|e| script::HostReply::Err(e.to_string()))
    }

    /// Fails closed: a session the agent no longer holds, or an agent that does not answer,
    /// stops the script.
    fn stopped(&mut self) -> bool {
        match self.server.call::<_, ScriptResult>(
            method::SCRIPT,
            &ScriptParams {
                op: "poll".into(),
                app: None,
                lease_ms: self.lease_ms,
            },
        ) {
            Ok(r) if !r.armed => {
                self.lost.get_or_insert_with(|| "the agent no longer holds this script's session: it restarted, the lease lapsed, or another client ended it".into());
                true
            }
            Ok(r) => r.stopped,
            Err(e) => {
                let msg = e.to_string();
                log(&format!("script poll failed: {msg}"));
                self.lost
                    .get_or_insert_with(|| format!("the agent did not answer: {}", outside(&msg)));
                true
            }
        }
    }
}
