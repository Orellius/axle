//! MCP JSON-RPC 2.0 protocol dispatcher, async job promotion, and logging.

use std::sync::Arc;
use std::time::Duration;

use axle_proto::{method, paths, Client};
use serde_json::{json, Value};

use crate::jobs;
use crate::parse::{str_arg, u64_arg};
use crate::server::{Output, Server};
use crate::tools;

pub const VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// One MCP message in, at most one response out (notifications get none).
pub fn handle(server: &mut Server, m: &Value) -> Option<Value> {
    let method = m.get("method").and_then(Value::as_str)?;
    let id = m.get("id").cloned()?;
    let params = m.get("params").cloned().unwrap_or(Value::Null);
    let result = match method {
        "initialize" => {
            let asked = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(VERSIONS[0]);
            let v = if VERSIONS.contains(&asked) {
                asked
            } else {
                VERSIONS[0]
            };
            let capabilities = if v == "2025-11-25" {
                json!({
                    "tools": {"listChanged": false},
                    "tasks": {
                        "list": {},
                        "cancel": {},
                        "requests": {
                            "tools": {"call": {}}
                        }
                    }
                })
            } else {
                json!({"tools": {"listChanged": false}})
            };
            Ok(json!({
                "protocolVersion": v,
                "capabilities": capabilities,
                "serverInfo": {"name": "axle", "title": "axle computer use", "version": env!("CARGO_PKG_VERSION")},
                "instructions": tools::INSTRUCTIONS
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(tools::list()),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            let task_meta = params.get("task").filter(|v| v.is_object());
            handle_tool_call(server, name, &args, task_meta)
        }
        "tasks/get" => {
            let Some(task_id) = params.get("taskId").and_then(Value::as_str) else {
                return Some(
                    json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32602, "message": "missing taskId"}}),
                );
            };
            match server.jobs.get(task_id, false) {
                Some(snap) => Ok(snap.to_mcp_task_json()),
                None => Err(json!({"code": -32602, "message": format!("unknown task '{task_id}'")})),
            }
        }
        "tasks/list" => {
            let tasks: Vec<Value> = server
                .jobs
                .list()
                .into_iter()
                .map(|s| s.to_mcp_task_json())
                .collect();
            Ok(json!({"tasks": tasks}))
        }
        "tasks/cancel" => {
            let Some(task_id) = params.get("taskId").and_then(Value::as_str) else {
                return Some(
                    json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32602, "message": "missing taskId"}}),
                );
            };
            match server.jobs.cancel(task_id) {
                Ok(snap) => Ok(snap.to_mcp_task_json()),
                Err(msg) => Err(json!({"code": -32602, "message": msg})),
            }
        }
        "tasks/result" => {
            let Some(task_id) = params.get("taskId").and_then(Value::as_str) else {
                return Some(
                    json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32602, "message": "missing taskId"}}),
                );
            };
            match server.jobs.wait(task_id, jobs::MAX_WAIT_MS) {
                Ok(outcome) => {
                    let snap = outcome.snapshot;
                    let content = snap
                        .content
                        .unwrap_or_else(|| vec![json!({"type": "text", "text": snap.status_message})]);
                    Ok(json!({"content": content, "isError": snap.is_error}))
                }
                Err(msg) => Err(json!({"code": -32602, "message": msg})),
            }
        }
        "resources/list" => Ok(json!({"resources": []})),
        "prompts/list" => Ok(json!({"prompts": []})),
        other => Err(json!({"code": -32601, "message": format!("method not found: {other}")})),
    };
    Some(match result {
        Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
        Err(e) => json!({"jsonrpc": "2.0", "id": id, "error": e}),
    })
}

fn env_auto_async_ms() -> Option<u64> {
    std::env::var("AXLE_AUTO_ASYNC_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
}

fn make_agent_stop_hook() -> jobs::CancelHook {
    Arc::new(|| {
        if let Ok(mut client) = Client::connect(&paths::socket(), Duration::from_secs(2)) {
            let _: Result<Value, _> = client.call(method::STOP, &json!({}));
        }
    })
}

fn handle_tool_call(
    server: &mut Server,
    name: &str,
    args: &Value,
    task_meta: Option<&Value>,
) -> Result<Value, Value> {
    if name == "run" {
        if let Some(action) = str_arg(args, "job_action") {
            let out = handle_job_action(&server.jobs, action, args);
            return Ok(json!({"content": out.content, "isError": out.is_error}));
        }
    }

    let async_eligible = matches!(name, "run" | "act");
    if async_eligible {
        if let Some(meta) = task_meta {
            let ttl_ms = meta
                .get("ttl")
                .and_then(Value::as_u64)
                .unwrap_or(jobs::DEFAULT_TASK_TTL_MS);
            let tool_name = name.to_owned();
            let args_owned = args.clone();
            let summary = summarize_tool_call(name, args);
            let hook = if name == "run" {
                Some(make_agent_stop_hook())
            } else {
                None
            };
            let outcome = server.jobs.launch(
                name,
                summary,
                jobs::LaunchMode::McpTask { ttl_ms },
                hook,
                move |_| {
                    let mut worker = Server::new();
                    worker.call_tool(&tool_name, &args_owned)
                },
            );
            return match outcome {
                jobs::LaunchOutcome::Promoted(snap) => Ok(json!({"task": snap.to_mcp_task_json()})),
                jobs::LaunchOutcome::Immediate(o) => {
                    Ok(json!({"content": o.content, "isError": o.is_error}))
                }
            };
        }

        let wait_ms = u64_arg(args, "wait_ms").or_else(env_auto_async_ms);
        if let Some(grace_ms) = wait_ms {
            let tool_name = name.to_owned();
            let args_owned = args.clone();
            let summary = summarize_tool_call(name, args);
            let hook = if name == "run" {
                Some(make_agent_stop_hook())
            } else {
                None
            };
            let outcome = server.jobs.launch(
                name,
                summary,
                jobs::LaunchMode::GraceWindow { grace_ms },
                hook,
                move |_| {
                    let mut worker = Server::new();
                    worker.call_tool(&tool_name, &args_owned)
                },
            );
            let o = match outcome {
                jobs::LaunchOutcome::Immediate(o) => o,
                jobs::LaunchOutcome::Promoted(snap) => snap.format_running_handle(),
            };
            return Ok(json!({"content": o.content, "isError": o.is_error}));
        }
    }

    let o = server.call_tool(name, args);
    Ok(json!({"content": o.content, "isError": o.is_error}))
}

fn summarize_tool_call(name: &str, args: &Value) -> String {
    let app = str_arg(args, "app").unwrap_or("?");
    if name == "run" {
        if let Some(sc) = str_arg(args, "script") {
            return format!("run script={sc} app={app}");
        }
        if let Some(code) = str_arg(args, "code") {
            return format!("run app={app} {code}");
        }
    }
    let steps = args
        .get("steps")
        .and_then(Value::as_array)
        .map(|a| a.len())
        .unwrap_or(0);
    format!("{name} app={app} steps={steps}")
}

fn handle_job_action(jobs: &jobs::JobRegistry, action: &str, args: &Value) -> Output {
    match action {
        "list" => {
            let items = jobs.list();
            if items.is_empty() {
                return Output::text("[no active or recent axle background jobs]".into());
            }
            let lines: Vec<String> = items
                .into_iter()
                .map(|j| {
                    format!(
                        "{}: status={} tool={} elapsed={}ms {}",
                        j.id,
                        j.status.as_tool_str(),
                        j.tool,
                        j.elapsed_ms,
                        j.summary
                    )
                })
                .collect();
            Output::text(lines.join("\n"))
        }
        "read" => {
            let Some(id) = str_arg(args, "job_id") else {
                return Output::error("job_action='read' requires 'job_id'".into());
            };
            jobs.read_delta(id).unwrap_or_else(Output::error)
        }
        "wait" => {
            let Some(id) = str_arg(args, "job_id") else {
                return Output::error("job_action='wait' requires 'job_id'".into());
            };
            let timeout_ms = u64_arg(args, "timeout_ms")
                .unwrap_or(15_000)
                .min(jobs::MAX_WAIT_MS);
            match jobs.wait(id, timeout_ms) {
                Ok(outcome) => jobs::JobRegistry::format_wait_output(&outcome),
                Err(e) => Output::error(e),
            }
        }
        "cancel" => {
            let Some(id) = str_arg(args, "job_id") else {
                return Output::error("job_action='cancel' requires 'job_id'".into());
            };
            match jobs.cancel(id) {
                Ok(snap) => Output::error(format!(
                    "[status=failed | job_id={}]\n{}",
                    snap.id, snap.status_message
                )),
                Err(e) => Output::error(e),
            }
        }
        other => Output::error(format!(
            "unknown job_action '{other}' (expected wait|read|cancel|list)"
        )),
    }
}

/// Append to `~/Library/Logs/axle/mcp.log` (never deleted) and stderr.
pub fn log(msg: &str) {
    use std::io::Write;
    let line = format!("{} [{}] {}\n", unix_ms(), std::process::id(), msg);
    let dir = paths::log_dir();
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("mcp.log"))
    {
        let _ = f.write_all(line.as_bytes());
    }
    eprint!("{line}");
}

fn unix_ms() -> String {
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    format!("{}.{:03}", d.as_secs(), d.subsec_millis())
}
