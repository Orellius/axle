//! The `run` tool's engine: a QuickJS sandbox (rquickjs) whose only way out is the `app` object.
//! No std or os module, no `require`, `import`, `fetch`, file, process or network access. Every
//! `app.*` call goes through a [`Host`], which drives the agent exactly as the tools do. Caps on
//! act steps, other calls and time; an Esc or `axle stop` aborts the script, and the abort cannot
//! be caught by the script (QuickJS's interrupt handler ends it).

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use rquickjs::{Context, Function, Runtime};
use serde_json::{json, Value};

/// A fresh runtime per run gets this much memory and native stack.
const MEMORY_LIMIT: usize = 64 << 20;
const STACK_LIMIT: usize = 1 << 20;
/// The kill switch is polled at most this often from inside running JS.
const POLL_EVERY: Duration = Duration::from_millis(250);
pub const MAX_LOGS: usize = 100;
pub const LOG_CHARS: usize = 300;
pub const RETURN_CHARS: usize = 4000;

#[derive(Clone, Copy, Debug)]
pub struct Caps {
    /// Act steps across the script.
    pub max_steps: usize,
    /// find, read and ocr calls.
    pub max_calls: usize,
    pub timeout: Duration,
}

impl Caps {
    pub const DEFAULT_STEPS: usize = 50;
    pub const MAX_STEPS: usize = 500;
    pub const DEFAULT_TIMEOUT_MS: u64 = 30_000;
    pub const MAX_TIMEOUT_MS: u64 = 120_000;
    pub const MAX_CALLS: usize = 200;

    pub fn new(max_steps: Option<u64>, timeout_ms: Option<u64>) -> Caps {
        Caps {
            max_steps: max_steps.map_or(Self::DEFAULT_STEPS, |n| (n as usize).clamp(1, Self::MAX_STEPS)),
            max_calls: Self::MAX_CALLS,
            timeout: Duration::from_millis(
                timeout_ms
                    .unwrap_or(Self::DEFAULT_TIMEOUT_MS)
                    .clamp(100, Self::MAX_TIMEOUT_MS),
            ),
        }
    }
}

/// How a run ended.
#[derive(Clone, Debug, PartialEq)]
pub enum End {
    Returned,
    /// Esc or `axle stop`.
    Stopped,
    StepCap(usize),
    CallCap(usize),
    Timeout(u64),
    /// A JS error (syntax, a throw, out of memory, stack overflow) or a host failure.
    Error(String),
}

impl End {
    pub fn describe(&self) -> String {
        match self {
            End::Returned => "returned".into(),
            End::Stopped => "stopped by Esc or `axle stop`".into(),
            End::StepCap(n) => format!(
                "aborted: step cap reached ({n} act steps; raise max_steps, at most {})",
                Caps::MAX_STEPS
            ),
            End::CallCap(n) => format!("aborted: call cap reached ({n} find/read/ocr calls)"),
            End::Timeout(ms) => format!(
                "aborted: timeout ({ms} ms; raise timeout_ms, at most {})",
                Caps::MAX_TIMEOUT_MS
            ),
            End::Error(_) => "script error".into(),
        }
    }
}

pub enum HostReply {
    Ok(Value),
    /// A failure the script sees as a thrown Error (it may catch it).
    Err(String),
    /// The kill switch fired inside the call.
    Stop,
}

/// What the sandbox can reach. `call` gets "find", "act", "read" or "ocr" and the time left.
pub trait Host {
    fn call(&mut self, name: &str, arg: Value, time_left: Duration) -> HostReply;
    /// Esc or `axle stop` came in.
    fn stopped(&mut self) -> bool;
}

#[derive(Debug)]
pub struct Outcome {
    pub end: End,
    /// The script's return value as JSON (None when it returned undefined or did not return).
    pub value: Option<String>,
    pub logs: Vec<String>,
    pub dropped_logs: usize,
    pub acts: usize,
    pub steps: usize,
    pub calls: usize,
    pub ms: u128,
}

struct State {
    caps: Caps,
    start: Instant,
    deadline: Instant,
    abort: Option<End>,
    logs: Vec<String>,
    dropped_logs: usize,
    acts: usize,
    steps: usize,
    calls: usize,
    last_poll: Instant,
}

fn clip(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_string();
    }
    let mut t: String = s.chars().take(n).collect();
    t.push('…');
    t
}

const PRELUDE: &str = r#"
(function (g) {
  const call = g.__call;
  const host = (n, a) => {
    const r = JSON.parse(call(n, JSON.stringify(a === undefined ? null : a)));
    if (r.abort !== undefined) throw new Error("axle: " + r.abort);
    if (r.e !== undefined) throw new Error(r.e);
    return r.v;
  };
  const str = (x) => {
    if (typeof x === "string") return x;
    try { const j = JSON.stringify(x); return j === undefined ? String(x) : j; } catch (e) { return String(x); }
  };
  g.app = Object.freeze({
    find: (q) => host("find", q || {}),
    act: (steps) => host("act", steps),
    read: (target, opts) => host("read", Object.assign({}, opts || {}, { target: target })),
    ocr: (rect) => host("ocr", rect || null),
    wait: (ms) => host("wait", ms),
  });
  g.log = (...a) => { host("log", a.map(str).join(" ")); };
  g.console = Object.freeze({ log: g.log });
  delete g.__call;
})(globalThis);
"#;

/// Run `code` (a function body: `return` gives the result) with `args` as a global.
pub fn run<H: Host + 'static>(host: Rc<RefCell<H>>, code: &str, args: &Value, caps: Caps) -> Outcome {
    let start = Instant::now();
    let st = Rc::new(RefCell::new(State {
        caps,
        start,
        deadline: start + caps.timeout,
        abort: None,
        logs: vec![],
        dropped_logs: 0,
        acts: 0,
        steps: 0,
        calls: 0,
        last_poll: start,
    }));
    let result = eval(host, st.clone(), code, args);
    let mut s = st.borrow_mut();
    let (end, value) = match (s.abort.take(), result) {
        (Some(a), _) => (a, None),
        (None, Ok(v)) => (End::Returned, v),
        (None, Err(_)) if Instant::now() >= s.deadline => {
            (End::Timeout(caps.timeout.as_millis() as u64), None)
        }
        (None, Err(m)) => (End::Error(m), None),
    };
    Outcome {
        end,
        value: value.map(|v| clip(&v, RETURN_CHARS)),
        logs: std::mem::take(&mut s.logs),
        dropped_logs: s.dropped_logs,
        acts: s.acts,
        steps: s.steps,
        calls: s.calls,
        ms: s.start.elapsed().as_millis(),
    }
}

fn eval<H: Host + 'static>(
    host: Rc<RefCell<H>>,
    st: Rc<RefCell<State>>,
    code: &str,
    args: &Value,
) -> Result<Option<String>, String> {
    let rt = Runtime::new().map_err(|e| format!("could not start the script engine: {e}"))?;
    rt.set_memory_limit(MEMORY_LIMIT);
    rt.set_max_stack_size(STACK_LIMIT);
    {
        let st = st.clone();
        let host = host.clone();
        rt.set_interrupt_handler(Some(Box::new(move || {
            let Ok(mut s) = st.try_borrow_mut() else {
                return false;
            };
            if s.abort.is_some() {
                return true;
            }
            let now = Instant::now();
            if now >= s.deadline {
                s.abort = Some(End::Timeout(s.caps.timeout.as_millis() as u64));
                return true;
            }
            if now.duration_since(s.last_poll) >= POLL_EVERY {
                s.last_poll = now;
                if let Ok(mut h) = host.try_borrow_mut() {
                    if h.stopped() {
                        s.abort = Some(End::Stopped);
                        return true;
                    }
                }
            }
            false
        })));
    }
    let ctx = Context::full(&rt).map_err(|e| format!("could not start the script engine: {e}"))?;
    let out = ctx.with(|ctx| -> Result<Option<String>, String> {
        let exc = |ctx: &rquickjs::Ctx<'_>| -> String {
            let v = ctx.catch();
            if let Some(e) = v.as_exception() {
                let msg = e.message().unwrap_or_default();
                let stack = e.stack().unwrap_or_default();
                let first = stack.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
                if first.is_empty() {
                    msg
                } else {
                    format!("{msg} ({first})")
                }
            } else if let Some(s) = v.as_string().and_then(|s| s.to_string().ok()) {
                s
            } else {
                format!("{v:?}")
            }
        };
        let f = {
            let st = st.clone();
            let host = host.clone();
            Function::new(ctx.clone(), move |name: String, arg: String| -> String { host_call(&st, &host, &name, &arg).to_string() })
        }
        .map_err(|e| e.to_string())?;
        ctx.globals().set("__call", f).map_err(|e| e.to_string())?;
        ctx.eval::<(), _>(PRELUDE).map_err(|_| exc(&ctx))?;
        let args_js = serde_json::to_string(args).unwrap_or_else(|_| "{}".into());
        ctx.eval::<(), _>(format!("globalThis.args = Object.freeze({args_js});")).map_err(|_| exc(&ctx))?;
        // The body starts on line 1 of the source, so error line numbers match the model's code.
        let src = format!(
            "(function(){{ const __r = (function(){{ {code}\n}})(); if (__r === undefined) return undefined; try {{ return JSON.stringify(__r); }} catch (e) {{ return JSON.stringify(\"(not JSON: \" + e + \")\"); }} }})()"
        );
        ctx.eval::<Option<String>, _>(src).map_err(|_| exc(&ctx))
    });
    // Free the context and runtime (and the closures holding `host`) before returning.
    drop(ctx);
    drop(rt);
    out
}

fn abort(st: &Rc<RefCell<State>>, e: End) -> Value {
    let mut s = st.borrow_mut();
    let d = e.describe();
    s.abort.get_or_insert(e);
    json!({"abort": d})
}

fn host_call<H: Host>(st: &Rc<RefCell<State>>, host: &Rc<RefCell<H>>, name: &str, arg: &str) -> Value {
    if let Some(a) = &st.borrow().abort {
        return json!({"abort": a.describe()});
    }
    let arg: Value = serde_json::from_str(arg).unwrap_or(Value::Null);
    let left = {
        let s = st.borrow();
        let now = Instant::now();
        if now >= s.deadline {
            let ms = s.caps.timeout.as_millis() as u64;
            drop(s);
            return abort(st, End::Timeout(ms));
        }
        s.deadline - now
    };
    if name == "log" {
        let mut s = st.borrow_mut();
        if s.logs.len() < MAX_LOGS {
            let l = clip(arg.as_str().unwrap_or(""), LOG_CHARS);
            s.logs.push(l);
        } else {
            s.dropped_logs += 1;
        }
        return json!({"v": null});
    }
    // The kill switch, before every app call.
    if host.borrow_mut().stopped() {
        return abort(st, End::Stopped);
    }
    match name {
        "wait" => {
            let want = Duration::from_millis(
                arg.as_u64()
                    .or_else(|| arg.as_f64().map(|f| f.max(0.0) as u64))
                    .unwrap_or(0),
            );
            let until = Instant::now() + want.min(left);
            while Instant::now() < until {
                std::thread::sleep(POLL_EVERY.min(until.saturating_duration_since(Instant::now())));
                if host.borrow_mut().stopped() {
                    return abort(st, End::Stopped);
                }
            }
            if want > left {
                let ms = st.borrow().caps.timeout.as_millis() as u64;
                return abort(st, End::Timeout(ms));
            }
            json!({"v": null})
        }
        "act" => {
            let n = arg.as_array().map_or(0, Vec::len);
            {
                let mut s = st.borrow_mut();
                if s.steps + n > s.caps.max_steps {
                    let cap = s.caps.max_steps;
                    drop(s);
                    return abort(st, End::StepCap(cap));
                }
                s.steps += n;
                s.acts += 1;
            }
            let r = host.borrow_mut().call("act", arg, left);
            let stopped = host.borrow_mut().stopped();
            reply(st, r, stopped)
        }
        "find" | "read" | "ocr" => {
            {
                let mut s = st.borrow_mut();
                if s.calls >= s.caps.max_calls {
                    let cap = s.caps.max_calls;
                    drop(s);
                    return abort(st, End::CallCap(cap));
                }
                s.calls += 1;
            }
            let r = host.borrow_mut().call(name, arg, left);
            reply(st, r, false)
        }
        other => json!({"e": format!("unknown app call {other:?}")}),
    }
}

fn reply(st: &Rc<RefCell<State>>, r: HostReply, stopped: bool) -> Value {
    if stopped {
        return abort(st, End::Stopped);
    }
    let late = {
        let s = st.borrow();
        (Instant::now() >= s.deadline).then(|| s.caps.timeout.as_millis() as u64)
    };
    if let Some(ms) = late {
        return abort(st, End::Timeout(ms));
    }
    match r {
        HostReply::Ok(v) => json!({"v": v}),
        HostReply::Err(m) => json!({"e": m}),
        HostReply::Stop => abort(st, End::Stopped),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A counter app: "press" adds one, read/find report "Count: N".
    #[derive(Default)]
    struct Fake {
        acts: Vec<Value>,
        count: usize,
        polls: usize,
        stop_after_polls: Option<usize>,
    }

    impl Host for Fake {
        fn call(&mut self, name: &str, arg: Value, _left: Duration) -> HostReply {
            match name {
                "act" => {
                    let n = arg
                        .as_array()
                        .map_or(0, |a| a.iter().filter(|s| s["op"] == "press").count());
                    self.count += n;
                    self.acts.push(arg);
                    HostReply::Ok(json!({"ok": true, "steps": [{"op": "press", "ok": true}]}))
                }
                "find" => HostReply::Ok(
                    json!([{"index": 3, "role": "statictext", "label": format!("Count: {}", self.count)}]),
                ),
                "read" => HostReply::Ok(json!(format!("Count: {}", self.count))),
                "ocr" => HostReply::Err("no screen in tests".into()),
                _ => HostReply::Err("?".into()),
            }
        }
        fn stopped(&mut self) -> bool {
            self.polls += 1;
            self.stop_after_polls.is_some_and(|n| self.polls > n)
        }
    }

    fn go(code: &str, caps: Caps) -> (Outcome, Rc<RefCell<Fake>>) {
        let h = Rc::new(RefCell::new(Fake::default()));
        (run(h.clone(), code, &json!({}), caps), h)
    }

    fn caps(steps: u64, ms: u64) -> Caps {
        Caps::new(Some(steps), Some(ms))
    }

    #[test]
    fn the_sandbox_has_no_way_out_but_app() {
        let (o, _) = go("return [typeof require, typeof fetch, typeof std, typeof os, typeof process, typeof __call, typeof print, typeof app.act, typeof log];", caps(5, 2000));
        assert_eq!(o.end, End::Returned);
        assert_eq!(
            o.value.as_deref(),
            Some(
                r#"["undefined","undefined","undefined","undefined","undefined","undefined","undefined","function","function"]"#
            )
        );
        let (o, _) = go("import * as os from 'os'; return 1;", caps(5, 2000));
        assert!(matches!(o.end, End::Error(_)), "{:?}", o.end);
        // The app object cannot be swapped for another host.
        let (o, _) = go("'use strict'; app.act = null; return 1;", caps(5, 2000));
        assert!(
            matches!(o.end, End::Error(ref m) if m.contains("read-only") || m.contains("not writable") || m.contains("assign")),
            "{:?}",
            o.end
        );
    }

    #[test]
    fn a_loop_presses_until_the_count_reads_five() {
        let (o, h) = go("while (app.read('count') !== 'Count: 5') app.act([{op: 'press', label: 'Press Me'}]); log('done', {n: 5}); return app.find({label: 'Count'})[0].label;", caps(50, 5000));
        assert_eq!(o.end, End::Returned);
        assert_eq!(o.value.as_deref(), Some("\"Count: 5\""));
        assert_eq!((o.acts, o.steps, h.borrow().acts.len()), (5, 5, 5));
        assert_eq!(o.calls, 7, "6 reads and 1 find");
        assert_eq!(o.logs, vec![r#"done {"n":5}"#.to_string()]);
    }

    #[test]
    fn an_infinite_loop_stops_at_the_timeout() {
        let t = Instant::now();
        let (o, _) = go("while (true) {}", caps(5, 300));
        assert_eq!(o.end, End::Timeout(300));
        assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
    }

    #[test]
    fn the_step_cap_aborts_and_a_catch_cannot_keep_it_going() {
        let (o, h) = go("for (;;) app.act([{op: 'press', label: 'x'}]);", caps(3, 5000));
        assert_eq!(o.end, End::StepCap(3));
        assert_eq!(h.borrow().acts.len(), 3);
        let t = Instant::now();
        let (o, h) = go("for (;;) { try { app.act([{op: 'press', label: 'x'}, {op: 'press', label: 'y'}]); } catch (e) {} }", caps(4, 5000));
        assert_eq!(o.end, End::StepCap(4));
        assert_eq!(h.borrow().acts.len(), 2);
        assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
        // A batch that would cross the cap does not start.
        let (o, h) = go("app.act([{op:'press',label:'a'},{op:'press',label:'b'}]); app.act([{op:'press',label:'c'},{op:'press',label:'d'}]); return 1;", caps(3, 5000));
        assert_eq!((o.end, h.borrow().acts.len()), (End::StepCap(3), 1));
    }

    #[test]
    fn a_stop_aborts_between_calls_and_inside_pure_js() {
        let h = Rc::new(RefCell::new(Fake {
            stop_after_polls: Some(3),
            ..Fake::default()
        }));
        let o = run(
            h.clone(),
            "for (;;) { try { app.act([{op: 'press', label: 'x'}]); } catch (e) {} }",
            &json!({}),
            caps(100, 5000),
        );
        assert_eq!(o.end, End::Stopped);
        assert!(h.borrow().acts.len() <= 3);
        let t = Instant::now();
        let h = Rc::new(RefCell::new(Fake {
            stop_after_polls: Some(1),
            ..Fake::default()
        }));
        let o = run(h.clone(), "while (true) {}", &json!({}), caps(100, 10_000));
        assert_eq!(o.end, End::Stopped);
        assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
    }

    #[test]
    fn errors_logs_and_return_values_come_back() {
        let (o, _) = go("throw new Error('boom');", caps(5, 2000));
        assert!(
            matches!(o.end, End::Error(ref m) if m.contains("boom")),
            "{:?}",
            o.end
        );
        let (o, _) = go("return (", caps(5, 2000));
        assert!(matches!(o.end, End::Error(_)));
        let (o, _) = go(
            "for (let i = 0; i < 105; i++) log('x'.repeat(400)); return undefined;",
            caps(5, 5000),
        );
        assert_eq!(
            (o.end, o.logs.len(), o.dropped_logs, o.value),
            (End::Returned, MAX_LOGS, 5, None)
        );
        assert_eq!(o.logs[0].chars().count(), LOG_CHARS + 1);
        let (o, _) = go(
            "try { app.ocr(); } catch (e) { return 'caught: ' + e.message; }",
            caps(5, 2000),
        );
        assert_eq!(o.value.as_deref(), Some("\"caught: no screen in tests\""));
        let (o, _) = go("const a = {}; a.self = a; return a;", caps(5, 2000));
        assert!(o.value.unwrap().contains("not JSON"));
    }

    #[test]
    fn memory_and_stack_are_limited() {
        let (o, _) = go(
            "const a = []; for (;;) a.push(new Array(100000).fill(1.5));",
            caps(5, 20_000),
        );
        assert!(matches!(o.end, End::Error(_)), "{:?}", o.end);
        let (o, _) = go("const f = (n) => f(n + 1) + 1; return f(0);", caps(5, 20_000));
        assert!(matches!(o.end, End::Error(_)), "{:?}", o.end);
    }
}
