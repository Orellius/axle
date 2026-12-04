//! `axle-mcp`: MCP over stdio (JSON-RPC 2.0, one message per line). stdout carries protocol
//! messages only; logs go to stderr and `~/Library/Logs/axle/mcp.log`. Exits on stdin EOF.

use std::io::{BufRead, Write};

use axle_mcp::{handle, log, Server};
use serde_json::{json, Value};

fn main() {
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    let mut server = Server::new();
    let stdin = std::io::stdin();
    let mut out = std::io::stdout().lock();
    log(&format!("axle-mcp {} started", env!("CARGO_PKG_VERSION")));
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                send(&mut out, &json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": format!("parse error: {e}")}}));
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
                send(&mut out, &resp);
            }
        }
    }
    log("stdin closed; exiting");
}

fn send(out: &mut impl Write, v: &Value) {
    let mut s = serde_json::to_string(v).unwrap_or_default();
    s.push('\n');
    let _ = out.write_all(s.as_bytes());
    let _ = out.flush();
}

