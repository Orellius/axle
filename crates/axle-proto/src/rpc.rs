//! JSON-RPC 2.0 envelope, error codes, method names, and newline framing.

use std::io::Write;

use serde::{Deserialize, Serialize};
use serde_json::Value;

// ---------- JSON-RPC envelope ----------

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Request {
    pub jsonrpc: String,
    pub id: u64,
    pub method: String,
    #[serde(default)]
    pub params: Value,
    /// Per-agent-session capability proving the caller holds read access to the
    /// agent's owner-only capability file (defense-in-depth alongside `LOCAL_PEERTOKEN`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_cap: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Response {
    pub jsonrpc: String,
    pub id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RpcError {
    pub code: i32,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

pub mod codes {
    pub const PARSE: i32 = -32700;
    pub const METHOD_NOT_FOUND: i32 = -32601;
    pub const INVALID_PARAMS: i32 = -32602;
    pub const INTERNAL: i32 = -32603;
    pub const APP_NOT_FOUND: i32 = 1;
    pub const NO_WINDOW: i32 = 2;
    /// The agent lacks the Accessibility grant.
    pub const NOT_TRUSTED: i32 = 3;
    /// Index re-resolution refused (`data` is a `ResolveError`).
    pub const RESOLVE: i32 = 4;
    /// The AX call failed (`data.ax_error` is the AXError).
    pub const ACTION_FAILED: i32 = 5;
    /// No input method can do this to this element.
    pub const NO_METHOD: i32 = 6;
    /// The window (or process) the caller's snapshot came from no longer exists.
    pub const WINDOW_GONE: i32 = 7;
    /// Policy refused (app mode, secure field, denied app, Axle's own window).
    pub const POLICY: i32 = 8;
    /// A query matched nothing, or several elements without `nth`.
    pub const QUERY: i32 = 9;
    /// `wait_for` timed out.
    pub const TIMEOUT: i32 = 10;
    /// Capture failed (no Screen Recording grant, window not capturable).
    pub const CAPTURE: i32 = 11;
    /// The user pressed Esc (kill switch); the batch stopped.
    pub const STOPPED: i32 = 12;
    /// Peer code-signature or session capability verification failed.
    pub const UNAUTHORIZED: i32 = 13;
}

impl Response {
    pub fn ok(id: u64, result: Value) -> Self {
        Response {
            jsonrpc: "2.0".into(),
            id,
            result: Some(result),
            error: None,
        }
    }
    pub fn err(id: u64, code: i32, message: impl Into<String>, data: Option<Value>) -> Self {
        Response {
            jsonrpc: "2.0".into(),
            id,
            result: None,
            error: Some(RpcError {
                code,
                message: message.into(),
                data,
            }),
        }
    }
}

// ---------- methods ----------

pub mod method {
    pub const HELLO: &str = "hello";
    pub const APPS: &str = "apps";
    pub const TREE: &str = "tree";
    pub const ACT: &str = "act";
    pub const CAPTURE: &str = "capture";
    pub const SETTLE: &str = "settle";
    pub const OPEN: &str = "open";
    pub const OCR: &str = "ocr";
    pub const POLICY: &str = "policy";
    /// Stop the running act batch (the kill switch from outside). Params: `{}`.
    pub const STOP: &str = "stop";
    /// A script (`run`) session: arm the kill switch for its whole length, poll it, disarm.
    /// Params: `ScriptParams`.
    pub const SCRIPT: &str = "script";
}

// ---------- framing ----------

pub fn write_line<W: Write, T: Serialize>(w: &mut W, v: &T) -> std::io::Result<()> {
    let mut s = serde_json::to_string(v).map_err(std::io::Error::other)?;
    s.push('\n');
    w.write_all(s.as_bytes())?;
    w.flush()
}
