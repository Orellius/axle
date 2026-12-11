//! Structured MCP errors, JSON argument parsers, and step/target translation.

use std::fmt;

use axle_core::Rect;
use axle_proto::{
    Button, Caret, ClientError, Direction, Query, Step, Target, TextTarget, WatchKind, WindowSel,
};
use serde_json::{json, Value};

use crate::format::outside;
use crate::server::{Mark, Server, Shown};

/// Structured error returned by MCP tool handlers and helpers.
#[derive(Debug)]
pub(crate) enum McpError {
    /// Structured JSON-RPC error from the Axle agent, preserving its numeric error code.
    Rpc { code: i32, message: String },
    /// Transport or protocol error talking to the Axle agent.
    Client(String),
    /// Invalid tool arguments or local validation failure.
    Invalid(String),
}

impl McpError {
    pub(crate) fn invalid(msg: impl Into<String>) -> Self {
        Self::Invalid(msg.into())
    }

    pub(crate) fn is_code(&self, code: i32) -> bool {
        matches!(self, Self::Rpc { code: c, .. } if *c == code)
    }
}

impl fmt::Display for McpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rpc { code, message } => write!(f, "{} (code {code})", outside(message)),
            Self::Client(s) | Self::Invalid(s) => f.write_str(s),
        }
    }
}

impl std::error::Error for McpError {}

impl From<ClientError> for McpError {
    fn from(e: ClientError) -> Self {
        match e {
            ClientError::Rpc(r) => Self::Rpc {
                code: r.code,
                message: r.message,
            },
            other => Self::Client(other.to_string()),
        }
    }
}

impl From<String> for McpError {
    fn from(s: String) -> Self {
        Self::Invalid(s)
    }
}

pub(crate) type McpResult<T> = Result<T, McpError>;

pub(crate) fn str_arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

pub(crate) fn f64_arg(args: &Value, key: &str) -> Option<f64> {
    args.get(key).and_then(Value::as_f64)
}

pub(crate) fn u64_arg(args: &Value, key: &str) -> Option<u64> {
    args.get(key).and_then(|v| {
        v.as_u64()
            .or_else(|| v.as_f64().filter(|f| *f >= 0.0).map(|f| f as u64))
    })
}

pub(crate) fn bool_arg(args: &Value, key: &str) -> bool {
    args.get(key).and_then(Value::as_bool).unwrap_or(false)
}

pub(crate) fn need_app(args: &Value) -> McpResult<String> {
    // A pid may come as a number.
    let pid = args.get("app").and_then(Value::as_u64).map(|n| n.to_string());
    str_arg(args, "app")
        .map(str::to_string)
        .or(pid)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| McpError::invalid("`app` is required (name, bundle id or pid; see `apps`)"))
}

pub(crate) fn window_sel(a: &Value) -> Option<WindowSel> {
    match a.get("window") {
        Some(Value::Number(n)) => n.as_u64().map(|id| WindowSel {
            id: Some(id as u32),
            ..Default::default()
        }),
        Some(Value::String(s)) => match s.parse::<u32>() {
            Ok(id) => Some(WindowSel {
                id: Some(id),
                ..Default::default()
            }),
            Err(_) if !s.is_empty() => Some(WindowSel {
                title: Some(s.clone()),
                ..Default::default()
            }),
            Err(_) => None,
        },
        _ => None,
    }
}

pub(crate) fn window_sel_is_implicit(sel: &WindowSel) -> bool {
    sel.pid.is_some()
}

impl Server {
    pub(crate) fn translate_marks(&self, app: &str, a: &Value, raw: &[Value]) -> McpResult<Vec<Value>> {
        let has_mark = |s: &Value| {
            s.get("mark").is_some()
                || s.get("path")
                    .and_then(Value::as_array)
                    .is_some_and(|p| p.iter().any(|t| t.get("mark").is_some()))
        };
        if !raw.iter().any(has_mark) {
            return Ok(raw.to_vec());
        }
        let key = self.key_for(app, a).ok_or_else(|| {
            McpError::invalid("mark targets need a state mode=image marks=true of this window first")
        })?;
        let marks = self.marks.get(&key).ok_or_else(|| {
            McpError::invalid(
                "no marks were drawn for this window; look with state mode=image marks=true first",
            )
        })?;
        // One target object: `mark` becomes an index, or text searched inside its box.
        let one = |s: &Value| -> McpResult<Value> {
            let Some(n) = s.get("mark") else {
                return Ok(s.clone());
            };
            let n = n
                .as_u64()
                .ok_or_else(|| McpError::invalid("`mark` must be a number"))?
                as usize;
            let m = n.checked_sub(1).and_then(|i| marks.get(i)).ok_or_else(|| {
                McpError::invalid(format!(
                    "mark {n} was not drawn on the last marked image of this window ({} marks)",
                    marks.len()
                ))
            })?;
            let mut o = s.as_object().cloned().unwrap_or_default();
            o.remove("mark");
            match m {
                Mark::Ax(i) => {
                    o.insert("index".into(), json!(i));
                }
                Mark::Ocr(t, f) => {
                    o.insert("ocr".into(), json!(t));
                    o.entry("within").or_insert(
                        json!({"x": f.x - 8.0, "y": f.y - 8.0, "w": f.w + 16.0, "h": f.h + 16.0}),
                    );
                }
            }
            Ok(Value::Object(o))
        };
        raw.iter()
            .map(|s| {
                let mut v = one(s)?;
                if let Some(p) = s.get("path").and_then(Value::as_array) {
                    let pts = p.iter().map(&one).collect::<McpResult<Vec<_>>>()?;
                    v["path"] = Value::Array(pts);
                }
                Ok(v)
            })
            .collect()
    }

    pub(crate) fn target(&self, v: &Value, seen: Option<&Shown>) -> McpResult<Option<Target>> {
        if let Some(i) = u64_arg(v, "index") {
            let m = seen.ok_or_else(|| McpError::invalid("index needs a state of this window first"))?;
            let fp = m.get(&(i as usize)).cloned().ok_or_else(|| {
                McpError::invalid(format!(
                    "index {i} was never shown to you for this window; look with state or find first"
                ))
            })?;
            return Ok(Some(Target::Index {
                index: i as usize,
                fingerprint: fp,
            }));
        }
        if let (Some(x), Some(y)) = (f64_arg(v, "x"), f64_arg(v, "y")) {
            if let Some(cid) = str_arg(v, "capture") {
                let c = self
                    .caps
                    .get(cid)
                    .ok_or_else(|| McpError::invalid(format!("unknown capture id {cid:?}")))?;
                if x < 0.0 || y < 0.0 || x > c.width as f64 || y > c.height as f64 {
                    return Err(McpError::invalid(format!(
                        "{x},{y} is outside capture {cid} ({}x{} px)",
                        c.width, c.height
                    )));
                }
                return Ok(Some(Target::Point {
                    x: c.origin.x + x / c.px_per_pt,
                    y: c.origin.y + y / c.px_per_pt,
                }));
            }
            return Ok(Some(Target::Point { x, y }));
        }
        if let Some(t) = str_arg(v, "ocr") {
            let within = match v.get("within") {
                None | Some(Value::Null) => None,
                Some(w) => match (f64_arg(w, "x"), f64_arg(w, "y"), f64_arg(w, "w"), f64_arg(w, "h")) {
                    (Some(x), Some(y), Some(ww), Some(hh)) if ww > 0.0 && hh > 0.0 => {
                        Some(Rect::new(x, y, ww, hh))
                    }
                    _ => return Err(McpError::invalid("`within` needs x, y, w, h (window points)")),
                },
            };
            return Ok(Some(Target::Text(TextTarget {
                text: t.to_string(),
                within,
                nth: u64_arg(v, "nth").map(|n| n as usize),
                dx: f64_arg(v, "dx").unwrap_or(0.0),
                dy: f64_arg(v, "dy").unwrap_or(0.0),
                next_column: bool_arg(v, "next_column"),
                right_of: str_arg(v, "right_of").map(str::to_string),
            })));
        }
        let q = Query {
            text: str_arg(v, "label").map(str::to_string),
            role: str_arg(v, "role").map(str::to_string),
            id: str_arg(v, "id").map(str::to_string),
            nth: u64_arg(v, "nth").map(|n| n as usize),
        };
        if q.text.is_some() || q.role.is_some() || q.id.is_some() {
            return Ok(Some(Target::Query(q)));
        }
        Ok(None)
    }

    pub(crate) fn step(&self, v: &Value, seen: Option<&Shown>) -> McpResult<Step> {
        let op = str_arg(v, "op").ok_or_else(|| McpError::invalid("missing `op`"))?;
        let need = |t: Option<Target>| {
            t.ok_or_else(|| {
                McpError::invalid(format!("{op} needs a target: index, label/role/id, ocr, or x,y"))
            })
        };
        let text = || {
            str_arg(v, "text")
                .map(str::to_string)
                .ok_or_else(|| McpError::invalid(format!("{op} needs `text`")))
        };
        let mods = || -> Vec<String> {
            v.get("modifiers")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(|m| m.as_str().map(str::to_string)).collect())
                .unwrap_or_default()
        };
        Ok(match op {
            "press" => Step::Press {
                target: need(self.target(v, seen)?)?,
                front: bool_arg(v, "front"),
            },
            "click" => Step::Click {
                target: need(self.target(v, seen)?)?,
                button: match str_arg(v, "button").unwrap_or("left") {
                    "left" => Button::Left,
                    "right" => Button::Right,
                    "middle" => Button::Middle,
                    b => return Err(McpError::invalid(format!("unknown button {b:?}"))),
                },
                count: u64_arg(v, "count").unwrap_or(1) as u32,
                modifiers: mods(),
                hold_ms: u64_arg(v, "hold_ms").unwrap_or(0),
            },
            "drag" => {
                let path = v
                    .get("path")
                    .and_then(Value::as_array)
                    .ok_or_else(|| McpError::invalid("drag needs `path`: a list of targets"))?;
                let pts = path
                    .iter()
                    .map(|t| {
                        self.target(t, seen).and_then(|x| {
                            x.ok_or_else(|| {
                                McpError::invalid(
                                    "each drag point needs index, label/role/id, ocr, or x,y",
                                )
                            })
                        })
                    })
                    .collect::<McpResult<Vec<_>>>()?;
                let to_app = str_arg(v, "to_app").map(str::to_string);
                let to_window = match v.get("to_window") {
                    None | Some(Value::Null) => None,
                    Some(Value::Number(n)) => n.as_u64().map(|id| WindowSel {
                        id: Some(id as u32),
                        ..WindowSel::default()
                    }),
                    Some(Value::String(s)) => Some(WindowSel {
                        title: Some(s.clone()),
                        ..WindowSel::default()
                    }),
                    _ => {
                        return Err(McpError::invalid(
                            "`to_window` must be a window id (number) or title substring",
                        ))
                    }
                };
                Step::Drag {
                    path: pts,
                    modifiers: mods(),
                    duration_ms: u64_arg(v, "duration_ms"),
                    to_app,
                    to_window,
                }
            }
            "set_value" => Step::SetValue {
                target: need(self.target(v, seen)?)?,
                value: match v.get("value") {
                    Some(Value::String(s)) => s.clone(),
                    Some(Value::Bool(b)) => b.to_string(),
                    Some(Value::Number(n)) => n.to_string(),
                    _ => return Err(McpError::invalid("set_value needs `value`")),
                },
            },
            "select_text" => Step::SelectText {
                target: need(self.target(v, seen)?)?,
                text: text()?,
                occurrence: u64_arg(v, "occurrence").map(|n| n as usize),
                caret: match str_arg(v, "caret").unwrap_or("select") {
                    "before" => Caret::Before,
                    "after" => Caret::After,
                    _ => Caret::Select,
                },
            },
            "action" => Step::Action {
                target: need(self.target(v, seen)?)?,
                name: str_arg(v, "name")
                    .ok_or_else(|| McpError::invalid("action needs `name`"))?
                    .to_string(),
            },
            "focus" => Step::Focus {
                target: need(self.target(v, seen)?)?,
            },
            "scroll" => Step::Scroll {
                target: self.target(v, seen)?,
                direction: match str_arg(v, "direction").unwrap_or("down") {
                    "up" => Direction::Up,
                    "down" => Direction::Down,
                    "left" => Direction::Left,
                    "right" => Direction::Right,
                    d => return Err(McpError::invalid(format!("unknown direction {d:?}"))),
                },
                pages: f64_arg(v, "pages"),
            },
            "key" => Step::Key {
                chord: str_arg(v, "chord")
                    .ok_or_else(|| McpError::invalid("key needs `chord`"))?
                    .to_string(),
                repeat: u64_arg(v, "repeat").unwrap_or(1) as u32,
                front: v.get("front").and_then(Value::as_bool).unwrap_or(false),
            },
            "type" => Step::Type {
                text: text()?,
                target: self.target(v, seen)?,
            },
            "paste" => Step::Paste {
                text: text()?,
                target: self.target(v, seen)?,
            },
            "menu" => Step::Menu {
                path: v
                    .get("path")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
                    .filter(|p: &Vec<String>| !p.is_empty())
                    .ok_or_else(|| McpError::invalid("menu needs `path`, e.g. [\"File\",\"Save\"]"))?,
            },
            "wait_for" => match self.target(v, None)? {
                Some(Target::Query(q)) => Step::WaitFor {
                    query: q,
                    text: None,
                    gone: bool_arg(v, "gone"),
                    timeout_ms: u64_arg(v, "timeout_ms"),
                },
                Some(Target::Text(t)) => Step::WaitFor {
                    query: Query::default(),
                    text: Some(t),
                    gone: bool_arg(v, "gone"),
                    timeout_ms: u64_arg(v, "timeout_ms"),
                },
                _ => return Err(McpError::invalid("wait_for needs label, role or id, or ocr")),
            },
            "wait_for_change" => {
                let watch = if let Some(nested) = v.get("watch").filter(|w| w.is_object()) {
                    serde_json::from_value::<WatchKind>(nested.clone()).map_err(|e| {
                        McpError::invalid(format!("invalid wait_for_change `watch`: {e}"))
                    })?
                } else {
                    let kind = str_arg(v, "kind").ok_or_else(|| {
                        McpError::invalid("wait_for_change needs `kind`: text_appear, text_disappear, pixels_idle, pixels_changed, or ax_changed")
                    })?;
                    let watch_text = || {
                        str_arg(v, "text")
                            .or_else(|| str_arg(v, "ocr"))
                            .map(str::to_string)
                            .ok_or_else(|| {
                                McpError::invalid(format!("wait_for_change {kind} needs `text`"))
                            })
                    };
                    match kind {
                        "text_appear" => WatchKind::TextAppear { text: watch_text()? },
                        "text_disappear" => WatchKind::TextDisappear { text: watch_text()? },
                        "pixels_idle" => WatchKind::PixelsIdle {
                            quiet_ms: u64_arg(v, "quiet_ms")
                                .unwrap_or(axle_core::watch::DEFAULT_QUIET_MS),
                        },
                        "pixels_changed" => WatchKind::PixelsChanged {
                            min_area_ratio: f64_arg(v, "min_area_ratio")
                                .unwrap_or(axle_core::watch::DEFAULT_MIN_AREA_RATIO),
                        },
                        "ax_changed" => WatchKind::AxChanged,
                        other => {
                            return Err(McpError::invalid(format!(
                                "unknown wait_for_change kind {other:?} (expected text_appear, text_disappear, pixels_idle, pixels_changed, or ax_changed)"
                            )));
                        }
                    }
                };
                watch.validate().map_err(McpError::invalid)?;
                Step::WaitForChange {
                    watch,
                    timeout_ms: u64_arg(v, "timeout_ms"),
                }
            }
            "read" => Step::Read {
                target: need(self.target(v, seen)?)?,
                tail: u64_arg(v, "tail").map(|n| n as usize),
                head: u64_arg(v, "head").map(|n| n as usize),
            },
            "wait" => Step::Wait {
                ms: u64_arg(v, "ms").unwrap_or(500),
            },
            "raise" => Step::Raise {
                stay: bool_arg(v, "stay"),
            },
            other => return Err(McpError::invalid(format!("unknown op {other:?}"))),
        })
    }
}
