//! `axle-mcp`: MCP over stdio (JSON-RPC 2.0, one message per line). stdout carries protocol
//! messages only; logs go to stderr and `~/Library/Logs/axle/mcp.log`. Exits on stdin EOF.

use std::io::{BufRead, Write};
use std::sync::{Arc, Mutex};

use axle_mcp::jobs::start_wakeup_server;
use axle_mcp::{handle, log, Server};
use serde_json::{json, Value};

fn main() {
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    let mut server = Server::new();
    let _wakeup_guard = start_wakeup_server(server.jobs()).ok();
    let out = Arc::new(Mutex::new(std::io::stdout()));

    {
        let out_notify = Arc::clone(&out);
        server.set_status_notifier(Arc::new(move |snap| {
            send_locked(
                &out_notify,
                &json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/tasks/status",
                    "params": snap.to_mcp_task_json()
                }),
            );
        }));
    }

    let stdin = std::io::stdin();
    log(&format!("axle-mcp {} started", env!("CARGO_PKG_VERSION")));
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                send_locked(
                    &out,
                    &json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": format!("parse error: {e}")}}),
                );
                continue;
            }
        };
        // Batches are not used by MCP clients since 2025-06-18; answer each element anyway.
        let msgs = match msg {
            Value::Array(a) => a,
            m => vec![m],
        };
        for m in msgs {
            if let Some(resp) = handle(&mut server, &m) {
                send_locked(&out, &resp);
            }
        }
    }
    drop(_wakeup_guard);
    server.clear_status_notifier();
    server.jobs().cancel_all();
    log("stdin closed; exiting");
}

fn send_locked(out: &Mutex<std::io::Stdout>, v: &Value) {
    let mut s = serde_json::to_string(v).unwrap_or_default();
    s.push('\n');
    let mut guard = out.lock().unwrap_or_else(|e| e.into_inner());
    let _ = guard.write_all(s.as_bytes());
    let _ = guard.flush();
}
