//! The wire between the front ends (`axle` CLI, later `axle-mcp`) and the agent (`Axle.app`).
//!
//! JSON-RPC 2.0, one JSON object per line, over a unix socket that only the owning user can
//! open. The agent also checks the peer uid. Bump [`PROTOCOL_VERSION`] on any breaking change;
//! `hello` reports it so a stale agent is caught by `axle doctor`.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use axle_core::execution::{BackgroundBackend, ExecutionPolicy, ExecutionState, NativeEffect};
pub use axle_core::integrity::{BatchIntegrity, BatchOutcome, InterruptedStep, StepEffect, StepPhase};
pub use axle_core::verify::{NextCall, StepVerification, VerificationStatus};
pub use axle_core::watch::{ActiveWatcherSummary, WatchKind};
pub use axle_core::{Fingerprint, Node, Rect, ResolveError, Resolved};

pub const PROTOCOL_VERSION: u32 = 4;

pub mod paths {
    //! Fixed locations. The bundle id and app path are frozen: TCC grants stick to them.
    use std::path::{Path, PathBuf};

    pub const BUNDLE_ID: &str = "com.orellius.axle.agent";
    pub const LAUNCH_AGENT_LABEL: &str = "com.orellius.axle.agent";
    pub const SIGN_IDENTITY: &str = "Axle Local Signing";
    pub const AGENT_EXE: &str = "axle-agent";

    pub fn home() -> PathBuf {
        PathBuf::from(std::env::var_os("HOME").expect("HOME is not set"))
    }
    /// `~/Applications/Axle.app`, or `$AXLE_APP`.
    pub fn app() -> PathBuf {
        std::env::var_os("AXLE_APP")
            .map(PathBuf::from)
            .unwrap_or_else(|| home().join("Applications/Axle.app"))
    }
    pub fn agent_exe() -> PathBuf {
        app().join("Contents/MacOS").join(AGENT_EXE)
    }
    /// `~/Library/Application Support/axle`, owner-only.
    pub fn support_dir() -> PathBuf {
        home().join("Library/Application Support/axle")
    }
    /// `~/Library/Application Support/axle/axle.sock`, or `$AXLE_SOCKET`.
    /// Where tools/build-app.sh installs `axle-mcp` and `axle` (the plugin's launcher looks here).
    pub fn bin_dir() -> PathBuf {
        support_dir().join("bin")
    }
    /// Saved replays (`run {save}`): `~/Library/Application Support/axle/recordings`, or
    /// `$AXLE_RECORDINGS`.
    pub fn recordings_dir() -> PathBuf {
        std::env::var_os("AXLE_RECORDINGS")
            .map(PathBuf::from)
            .unwrap_or_else(|| support_dir().join("recordings"))
    }

    pub fn socket() -> PathBuf {
        std::env::var_os("AXLE_SOCKET")
            .map(PathBuf::from)
            .unwrap_or_else(|| support_dir().join("axle.sock"))
    }
    /// Session capability file paired with a socket path (`$AXLE_SESSION_CAP`, else sibling
    /// `session.cap` in the same 0700 directory as the socket).
    pub fn session_cap_for_socket(socket_path: &Path) -> PathBuf {
        if let Some(p) = std::env::var_os("AXLE_SESSION_CAP") {
            return PathBuf::from(p);
        }
        socket_path
            .parent()
            .map(|d| d.join("session.cap"))
            .unwrap_or_else(|| support_dir().join("session.cap"))
    }
    /// Default session capability path for the active socket.
    pub fn session_cap() -> PathBuf {
        session_cap_for_socket(&socket())
    }
    /// User UI/mode preferences: `~/Library/Application Support/axle/prefs.json`, or `$AXLE_PREFS`.
    /// Strictly separate from `policy.json` (which only `prompt.rs` may write).
    pub fn prefs() -> PathBuf {
        std::env::var_os("AXLE_PREFS")
            .map(PathBuf::from)
            .unwrap_or_else(|| support_dir().join("prefs.json"))
    }
    /// `~/Library/Logs/axle`. axle appends here and never deletes.
    pub fn log_dir() -> PathBuf {
        home().join("Library/Logs/axle")
    }
    pub fn launch_agent_plist() -> PathBuf {
        home()
            .join("Library/LaunchAgents")
            .join(format!("{LAUNCH_AGENT_LABEL}.plist"))
    }
}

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

/// `script`: `op` is "begin" (arm Esc and the overlay, clear the script's stop flag), "poll"
/// (renew the lease, report a stop) or "end" (disarm). The lease lapses by itself `lease_ms`
/// after the last begin or poll, so a client that dies cannot leave Esc armed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScriptParams {
    pub op: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    #[serde(default)]
    pub lease_ms: u64,
}

/// The answer to `script`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScriptResult {
    /// Esc or `axle stop` came in since the script began.
    pub stopped: bool,
    /// The script session is still armed (false after `end`, a lapsed lease, another client's
    /// `end`, or an agent restart): a script must not go on without its kill switch.
    #[serde(default)]
    pub armed: bool,
    pub esc_available: bool,
}

/// The answer to `stop`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StopResult {
    /// A batch was running and will end with STOPPED at its next check.
    pub was_running: bool,
    /// Whether Esc also works (the keyboard event tap exists).
    pub esc_available: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Grants {
    pub accessibility: bool,
    pub screen_recording: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Hello {
    pub protocol: u32,
    pub agent_version: String,
    pub pid: u32,
    pub exe: String,
    pub grants: Grants,
}

/// Which window of an app. Default: the focused window, else the main window, else the first.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct WindowSel {
    /// Exact CGWindowID; refuses if that window is gone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u32>,
    /// Case-insensitive substring of the window title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The pid the caller saw; refuses if `target` now resolves to another process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<i32>,
}

/// `target`: a pid, a bundle id, an app name or an executable name (case-insensitive).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TreeParams {
    pub target: String,
    #[serde(default)]
    pub window: WindowSel,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_nodes: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_depth: Option<usize>,
    /// Wait for the app's AX notifications to go quiet before walking.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settle: Option<Settle>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AppInfo {
    pub name: String,
    pub pid: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WindowInfo {
    pub title: String,
    /// Screen points, top-left origin. Node frames are relative to this origin.
    pub frame: Rect,
    #[serde(default)]
    pub cg_window_id: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub app: AppInfo,
    pub window: WindowInfo,
    pub root: Node,
    pub walk_ms: u64,
    /// The walk hit `max_nodes` or `max_depth`.
    pub truncated: bool,
    /// Policy mode for this app (`full`, `click`, `observe`, `deny`).
    #[serde(default)]
    pub mode: String,
    /// Areas of the window no AX element covers (custom-drawn), window points.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub custom: Vec<Rect>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub popups: Vec<Popup>,
}

// ----- apps -----

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AppWindow {
    pub cg_window_id: u32,
    pub title: String,
    /// Screen points, top-left origin.
    pub frame: Rect,
    pub on_screen: bool,
    /// Display index (0 = main) holding the window's center.
    #[serde(default)]
    pub display: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AppEntry {
    pub app: AppInfo,
    pub active: bool,
    pub hidden: bool,
    pub windows: Vec<AppWindow>,
    pub mode: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Display {
    pub index: u32,
    /// Global points, top-left origin.
    pub frame: Rect,
    pub scale: f64,
    pub main: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AppsResult {
    pub apps: Vec<AppEntry>,
    pub displays: Vec<Display>,
    pub frontmost_pid: i32,
}

// ----- settle -----

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Settle {
    /// No AX notification for this long counts as settled.
    pub quiet_ms: u64,
    /// Always wait at least this long.
    pub min_ms: u64,
    /// Never wait longer than this.
    pub cap_ms: u64,
}

impl Default for Settle {
    fn default() -> Self {
        Settle {
            quiet_ms: 150,
            min_ms: 40,
            cap_ms: 1500,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SettleParams {
    pub target: String,
    #[serde(default)]
    pub settle: Settle,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SettleResult {
    pub waited_ms: u64,
    pub events: u64,
    /// Hit `cap_ms` with events still arriving.
    pub capped: bool,
}

// ----- act -----

/// How a step names its element. The front end turns model input (an index from the last
/// snapshot, a capture-pixel point) into one of these.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Target {
    /// An index from the snapshot the caller saw, with that node's fingerprint.
    Index { index: usize, fingerprint: Fingerprint },
    /// Resolved against a fresh walk at this step; must be unique unless `nth` is set.
    Query(Query),
    /// Window points (relative to the window's top-left).
    Point { x: f64, y: f64 },
    /// Text found by OCR at this step, in the app's pop-ups first, then the window (for
    /// custom-drawn UI). Must be unique unless `nth` is set.
    Text(TextTarget),
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TextTarget {
    /// Case-insensitive, whitespace folded; a whole OCR line wins over words inside a line.
    pub text: String,
    /// Look only inside this rect (window points).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub within: Option<Rect>,
    /// 0-based pick among several matches, in reading order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nth: Option<usize>,
    /// Offset from the match's center, in points (the value cell on a label's row).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub dx: f64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub dy: f64,
    /// When true, target the nearest OCR cell to the right on the same row (e.g. a property grid value cell).
    #[serde(default, skip_serializing_if = "is_false")]
    pub next_column: bool,
    /// Restrict matches to text appearing on the same row to the right of this anchor label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub right_of: Option<String>,
}

fn is_false(v: &bool) -> bool {
    !*v
}

fn is_zero(v: &f64) -> bool {
    *v == 0.0
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Query {
    /// Case-insensitive; exact label/value matches win over substring matches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Role or subrole, with or without the `AX` prefix (`button`, `AXTextField`, `CloseButton`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// Exact AXIdentifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// 0-based pick among several matches, in tree order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nth: Option<usize>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Button {
    #[default]
    Left,
    Right,
    Middle,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Caret {
    #[default]
    Select,
    Before,
    After,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Up,
    Down,
    Left,
    Right,
}

fn one() -> u32 {
    1
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Step {
    /// Semantic activation: AXPress, else a foreground click at the element's center.
    Press {
        target: Target,
        /// Press with the app in front: for controls whose action goes to the focused element
        /// (a format bar's bold button), which a background app ignores. axle also does this by
        /// itself next to a focused text element (`act.rs`).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        front: bool,
    },
    /// A physical click (foreground, focus restored afterwards).
    Click {
        target: Target,
        #[serde(default)]
        button: Button,
        #[serde(default = "one")]
        count: u32,
        #[serde(default)]
        modifiers: Vec<String>,
        #[serde(default)]
        hold_ms: u64,
    },
    /// Press at the first point, move through the rest, release at the last.
    Drag {
        path: Vec<Target>,
        #[serde(default)]
        modifiers: Vec<String>,
        #[serde(default)]
        duration_ms: Option<u64>,
        /// Optional target app for the final drop point (cross-app drag & drop).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to_app: Option<String>,
        /// Optional target window for the final drop point (cross-window/cross-app drag & drop).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to_window: Option<WindowSel>,
    },
    SetValue {
        target: Target,
        value: String,
    },
    SelectText {
        target: Target,
        text: String,
        #[serde(default)]
        occurrence: Option<usize>,
        #[serde(default)]
        caret: Caret,
    },
    /// Any AX action (`AXShowMenu`, `AXIncrement`, `AXRaise`, `AXConfirm`, …; the prefix may be omitted).
    Action {
        target: Target,
        name: String,
    },
    Focus {
        target: Target,
    },
    Scroll {
        #[serde(default)]
        target: Option<Target>,
        direction: Direction,
        #[serde(default)]
        pages: Option<f64>,
    },
    /// A chord such as `cmd+shift+s`, `Return`, `Escape`, `Down`, `KP_0`.
    Key {
        chord: String,
        #[serde(default = "one")]
        repeat: u32,
        /// Send with the app in front (HID) instead of to its pid. For shortcuts a background
        /// app ignores and no menu item carries.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        front: bool,
    },
    Type {
        text: String,
        #[serde(default)]
        target: Option<Target>,
    },
    /// Put text on the pasteboard, paste with ⌘V, then restore the user's pasteboard.
    Paste {
        text: String,
        #[serde(default)]
        target: Option<Target>,
    },
    /// Menu bar path, e.g. ["File", "Save As…"]; items match case-insensitively, `…` optional.
    Menu {
        path: Vec<String>,
    },
    /// Until an element matching `query` (or OCR text matching `text`) appears, or is gone.
    WaitFor {
        #[serde(default)]
        query: Query,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<TextTarget>,
        #[serde(default)]
        gone: bool,
        #[serde(default)]
        timeout_ms: Option<u64>,
    },
    /// Reactive zero-token watcher: sleeps on SCStream dirty rects, incremental OCR, or
    /// AXObserver until `watch` triggers, `timeout_ms` elapses, or Esc stops the batch.
    WaitForChange {
        watch: WatchKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
    },
    Wait {
        ms: u64,
    },
    /// Return an element's text (value, else label) as lines: the last `tail` (default 40), or
    /// the first `head`. A text target returns the matched OCR line.
    Read {
        target: Target,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tail: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        head: Option<usize>,
    },
    /// Bring this window to the front of its app and the app to the front, for the rest of the
    /// batch. The user's front app comes back after the batch, unless `stay`.
    Raise {
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        stay: bool,
    },
}

impl Step {
    pub fn op(&self) -> &'static str {
        match self {
            Step::Press { .. } => "press",
            Step::Click { .. } => "click",
            Step::Drag { .. } => "drag",
            Step::SetValue { .. } => "set_value",
            Step::SelectText { .. } => "select_text",
            Step::Action { .. } => "action",
            Step::Focus { .. } => "focus",
            Step::Scroll { .. } => "scroll",
            Step::Key { .. } => "key",
            Step::Type { .. } => "type",
            Step::Paste { .. } => "paste",
            Step::Menu { .. } => "menu",
            Step::WaitFor { .. } => "wait_for",
            Step::WaitForChange { .. } => "wait_for_change",
            Step::Wait { .. } => "wait",
            Step::Read { .. } => "read",
            Step::Raise { .. } => "raise",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActParams {
    pub target: String,
    #[serde(default)]
    pub window: WindowSel,
    pub steps: Vec<Step>,
    #[serde(default)]
    pub settle: Settle,
    /// Return the settled tree of the app's focused window after the batch.
    #[serde(default)]
    pub snapshot_after: bool,
    /// If the batch needs a mode the app lacks, Axle asks the user in a prompt. This may
    /// shorten the prompt's wait (0 = refuse without asking), never lengthen it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_timeout_ms: Option<u64>,
    /// Optional execution policy requested by the caller. May only keep or narrow the host's
    /// effective policy — never escalate `StrictBackground` to `ForegroundExplicit`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_policy: Option<ExecutionPolicy>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StepResult {
    pub op: String,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    /// The element acted on, by index in the walk used at that step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved: Option<Resolved>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
    /// App text a step returns (`read`): untrusted, shown inside `<ui-data>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
    /// Structured verification of whether this step's effect was observed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<StepVerification>,
    pub ms: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActResult {
    pub results: Vec<StepResult>,
    /// Index of the step that failed; later steps did not run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped_at: Option<usize>,
    pub settle: SettleResult,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<Snapshot>,
    /// Pixel comparison before/after, for windows with custom-drawn regions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pixels: Option<Pixels>,
    /// The app's pop-up windows open after the batch.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub popups: Vec<Popup>,
    /// Windows of the app that appeared during the batch (pop-ups and menus excluded). The
    /// snapshot follows the one that became main or focused.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub new_windows: Vec<WindowInfo>,
    pub total_ms: u64,
    /// Structured environment integrity during the batch (separate from step outcome).
    #[serde(default)]
    pub integrity: BatchIntegrity,
    /// Structured execution outcome of the batch.
    #[serde(default)]
    pub outcome: BatchOutcome,
    /// Details of the step interrupted by taint, monitor fault, or stop (if any).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interrupted_step: Option<InterruptedStep>,
    /// True iff `integrity == BatchIntegrity::Clean` (no user-input taint, monitor fault,
    /// or external focus/display conflict).
    #[serde(default = "default_test_valid")]
    pub test_valid: bool,
}

const fn default_test_valid() -> bool {
    true
}

/// What changed on screen in the target window, outside its animated areas.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Pixels {
    /// Window-point rects of changed tiles (merged).
    pub changed: Vec<Rect>,
    /// Areas that change by themselves (an animated viewport), not compared.
    pub masked: Vec<Rect>,
    /// Tiles compared.
    pub tiles: u32,
    pub ms: u64,
    /// Every region was one flat color at the baseline (nothing drawn): only the baseline and
    /// one after-capture were compared.
    #[serde(default, skip_serializing_if = "is_false")]
    pub blank: bool,
}

/// A window of the target app above the normal layer (a menu, a Qt drop-down, a tooltip).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Popup {
    pub id: u32,
    /// Window points of the target window (may extend past it).
    pub frame: Rect,
    pub layer: i32,
    /// Number of AX elements inside (0: custom-drawn, read it with OCR).
    pub ax_nodes: usize,
}

// ----- capture -----

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageFormat {
    #[default]
    Jpeg,
    Png,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CaptureParams {
    pub target: String,
    #[serde(default)]
    pub window: WindowSel,
    /// Window points to crop to; the whole window if absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rect: Option<Rect>,
    /// Longest output side in pixels (downscales only, keeps aspect).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_dim: Option<u32>,
    /// Output pixels per window point before `max_dim` (default: the display's scale). Zoom uses >1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scale: Option<f64>,
    #[serde(default)]
    pub format: ImageFormat,
    /// JPEG quality 0–1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<f64>,
    /// Also return 32-px tile hashes of the image (rows top to bottom).
    #[serde(default)]
    pub tile_hashes: bool,
    /// Numbered boxes to draw on the image (set-of-marks).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub marks: Vec<MarkBox>,
}

/// A numbered box drawn on a capture: an AX element's frame or an OCR line's, in window points.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MarkBox {
    pub n: u32,
    pub rect: Rect,
    /// An OCR line (drawn in another colour) rather than an AX element.
    #[serde(default, skip_serializing_if = "is_false")]
    pub ocr: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CaptureResult {
    pub data_b64: String,
    pub mime: String,
    pub width: u32,
    pub height: u32,
    /// Window-point rect the image covers.
    pub origin: Rect,
    /// Image pixels per window point (x and y are equal).
    pub px_per_pt: f64,
    pub window: WindowInfo,
    pub ms: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tiles: Vec<u64>,
    #[serde(default)]
    pub tile_cols: u32,
}

// ----- ocr -----

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OcrParams {
    pub target: String,
    #[serde(default)]
    pub window: WindowSel,
    /// Window points; the whole window if absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rect: Option<Rect>,
    /// Upscale before recognition (3 reads small 1× UI text best, spike S5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upscale: Option<f64>,
    #[serde(default)]
    pub fast: bool,
    /// Without `rect`: read each custom-drawn region at 3× and the app's pop-ups, instead of
    /// the whole window at 1×.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub regions: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OcrLine {
    pub text: String,
    pub confidence: f32,
    /// Window points.
    pub frame: Rect,
    /// The pop-up window it was read in, if not the target window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub popup: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OcrResult {
    pub lines: Vec<OcrLine>,
    pub window: WindowInfo,
    pub ms: u64,
    /// The rects read (window points), when `regions` was set.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub regions: Vec<Rect>,
}

// ----- open -----

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OpenParams {
    /// App name, bundle id or .app path; or a file/folder path to open with its default app.
    pub what: String,
    /// Open with this app (name or bundle id) when `what` is a file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub with: Option<String>,
    /// Bring it to the front (default: stay in the background).
    #[serde(default)]
    pub activate: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OpenResult {
    pub app: AppInfo,
    pub launched: bool,
}

// ----- policy -----

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PolicyEntry {
    pub app: String,
    pub mode: String,
    pub why: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PolicyResult {
    pub path: String,
    /// Mode for apps the policy does not list (`observe` in allowlist mode, else `full`).
    pub default_mode: String,
    pub entries: Vec<PolicyEntry>,
}

// ---------- framing ----------

pub fn write_line<W: Write, T: Serialize>(w: &mut W, v: &T) -> std::io::Result<()> {
    let mut s = serde_json::to_string(v).map_err(std::io::Error::other)?;
    s.push('\n');
    w.write_all(s.as_bytes())?;
    w.flush()
}

// ---------- client ----------

#[derive(Debug)]
pub enum ClientError {
    /// Could not reach the agent (not running, wrong socket).
    Connect(std::io::Error),
    /// The connection was dead before the request went out (the agent restarted): nothing
    /// reached the agent, so any method may be retried on a new connection.
    NotSent(std::io::Error),
    Io(std::io::Error),
    Protocol(String),
    Rpc(RpcError),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClientError::Connect(e) => write!(
                f,
                "cannot reach the axle agent: {e} (is it installed? try `axle doctor`)"
            ),
            ClientError::NotSent(e) => write!(
                f,
                "the agent connection was closed before the request was sent: {e}"
            ),
            ClientError::Io(e) => write!(f, "socket error: {e}"),
            ClientError::Protocol(m) => write!(f, "protocol error: {m}"),
            ClientError::Rpc(e) => write!(f, "{} (code {})", e.message, e.code),
        }
    }
}

impl std::error::Error for ClientError {}

pub struct Client {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    next_id: u64,
    session_cap: Option<String>,
}

impl Client {
    pub fn connect(path: &Path, timeout: Duration) -> Result<Client, ClientError> {
        let s = UnixStream::connect(path).map_err(ClientError::Connect)?;
        s.set_read_timeout(Some(timeout)).map_err(ClientError::Io)?;
        s.set_write_timeout(Some(timeout)).map_err(ClientError::Io)?;
        let writer = s.try_clone().map_err(ClientError::Io)?;
        let cap_path = paths::session_cap_for_socket(path);
        let session_cap = std::fs::read_to_string(&cap_path)
            .ok()
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());
        Ok(Client {
            reader: BufReader::new(s),
            writer,
            next_id: 1,
            session_cap,
        })
    }

    /// The agent closed its end (it restarted): a non-blocking peek reads end-of-file. Nothing
    /// is buffered between requests, so any byte or EOF here means the connection is stale.
    fn peer_closed(&self) -> bool {
        use std::os::unix::io::AsRawFd;
        extern "C" {
            fn recv(fd: i32, buf: *mut u8, len: usize, flags: i32) -> isize;
        }
        const MSG_PEEK: i32 = 0x2;
        const MSG_DONTWAIT: i32 = 0x80; // macOS
        if !self.reader.buffer().is_empty() {
            return true;
        }
        let mut b = [0u8; 1];
        let n = unsafe {
            recv(
                self.reader.get_ref().as_raw_fd(),
                b.as_mut_ptr(),
                1,
                MSG_PEEK | MSG_DONTWAIT,
            )
        };
        n >= 0 || std::io::Error::last_os_error().kind() != std::io::ErrorKind::WouldBlock
    }

    /// 120 s: an act can wait on Axle's grant prompt (at most 90 s) and on its own waits.
    pub fn connect_default() -> Result<Client, ClientError> {
        Client::connect(&paths::socket(), Duration::from_secs(120))
    }

    pub fn call<P: Serialize, R: DeserializeOwned>(
        &mut self,
        method: &str,
        params: &P,
    ) -> Result<R, ClientError> {
        let id = self.next_id;
        self.next_id += 1;
        let params = serde_json::to_value(params).map_err(|e| ClientError::Protocol(e.to_string()))?;
        let req = Request {
            jsonrpc: "2.0".into(),
            id,
            method: method.into(),
            params,
            session_cap: self.session_cap.clone(),
        };
        if self.peer_closed() {
            return Err(ClientError::NotSent(std::io::Error::from(
                std::io::ErrorKind::ConnectionReset,
            )));
        }
        write_line(&mut self.writer, &req).map_err(ClientError::NotSent)?;
        let mut line = String::new();
        let n = self.reader.read_line(&mut line).map_err(ClientError::Io)?;
        if n == 0 {
            return Err(ClientError::Protocol("agent closed the connection".into()));
        }
        let resp: Response = serde_json::from_str(&line)
            .map_err(|e| ClientError::Protocol(format!("bad response: {e}")))?;
        if resp.id != id {
            return Err(ClientError::Protocol(format!(
                "response id {} for request {id}",
                resp.id
            )));
        }
        if let Some(e) = resp.error {
            return Err(ClientError::Rpc(e));
        }
        let v = resp
            .result
            .ok_or_else(|| ClientError::Protocol("response has neither result nor error".into()))?;
        serde_json::from_value(v).map_err(|e| ClientError::Protocol(format!("bad result: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_roundtrip() {
        let p = TreeParams {
            target: "fixture-app".into(),
            window: WindowSel::default(),
            max_nodes: None,
            max_depth: Some(3),
            settle: None,
        };
        let req = Request {
            jsonrpc: "2.0".into(),
            id: 7,
            method: method::TREE.into(),
            params: serde_json::to_value(&p).unwrap(),
            session_cap: None,
        };
        let s = serde_json::to_string(&req).unwrap();
        assert!(!s.contains('\n'));
        let back: Request = serde_json::from_str(&s).unwrap();
        assert_eq!(serde_json::from_value::<TreeParams>(back.params).unwrap(), p);
    }

    #[test]
    fn error_response_shape() {
        let r = Response::err(
            3,
            codes::RESOLVE,
            "stale",
            Some(serde_json::json!({"kind":"stale","index":4})),
        );
        let v: Value = serde_json::to_value(&r).unwrap();
        assert_eq!(v["error"]["code"], 4);
        assert!(v.get("result").is_none());
    }

    #[test]
    fn client_against_a_fake_agent() {
        let dir = std::env::temp_dir().join(format!("axle-proto-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("t.sock");
        let _ = std::fs::remove_file(&sock);
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let t = std::thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut w = s;
            for _ in 0..2 {
                let mut line = String::new();
                r.read_line(&mut line).unwrap();
                let req: Request = serde_json::from_str(&line).unwrap();
                let resp = if req.method == method::HELLO {
                    let h = Hello {
                        protocol: PROTOCOL_VERSION,
                        agent_version: "t".into(),
                        pid: 1,
                        exe: "x".into(),
                        grants: Grants {
                            accessibility: true,
                            screen_recording: false,
                        },
                    };
                    Response::ok(req.id, serde_json::to_value(h).unwrap())
                } else {
                    Response::err(req.id, codes::METHOD_NOT_FOUND, "no", None)
                };
                write_line(&mut w, &resp).unwrap();
            }
        });
        let mut c = Client::connect(&sock, Duration::from_secs(5)).unwrap();
        let h: Hello = c.call(method::HELLO, &serde_json::json!({})).unwrap();
        assert_eq!(h.protocol, PROTOCOL_VERSION);
        match c.call::<_, Value>("nope", &serde_json::json!({})) {
            Err(ClientError::Rpc(e)) => assert_eq!(e.code, codes::METHOD_NOT_FOUND),
            other => panic!("{other:?}"),
        }
        t.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn step_result_verification_roundtrip_and_backward_compat() {
        // Legacy payload without `verification` deserializes with `verification: None`.
        let legacy = serde_json::json!({
            "op": "press",
            "ok": true,
            "method": "ax_press",
            "index": 3,
            "ms": 12
        });
        let parsed: StepResult = serde_json::from_value(legacy).unwrap();
        assert_eq!(parsed.verification, None);
        let re_encoded = serde_json::to_string(&parsed).unwrap();
        assert!(
            !re_encoded.contains("verification"),
            "None verification must be omitted: {re_encoded}"
        );

        // Populated verification round-trips cleanly with snake_case status.
        let verified = StepResult {
            op: "press".into(),
            ok: true,
            method: Some("ax_press".into()),
            index: Some(3),
            resolved: None,
            note: String::new(),
            text: None,
            error: None,
            verification: Some(StepVerification {
                status: VerificationStatus::SuspectedNoop,
                reason: "press produced zero AX diff and zero pixel delta".into(),
                hint: Some("Retry with front: true.".into()),
                next_call: Some(NextCall::new(
                    "act",
                    serde_json::json!({"steps": [{"op": "press", "index": 3, "front": true}]}),
                )),
            }),
            ms: 15,
        };
        let wire = serde_json::to_string(&verified).unwrap();
        assert!(wire.contains("\"status\":\"suspected_noop\""), "{wire}");
        let back: StepResult = serde_json::from_str(&wire).unwrap();
        assert_eq!(back, verified);
    }

    #[test]
    fn step_wait_for_change_roundtrips_all_watch_kinds() {
        let steps = vec![
            Step::WaitForChange {
                watch: WatchKind::TextAppear { text: "Done".into() },
                timeout_ms: Some(15_000),
            },
            Step::WaitForChange {
                watch: WatchKind::TextDisappear {
                    text: "Building...".into(),
                },
                timeout_ms: None,
            },
            Step::WaitForChange {
                watch: WatchKind::PixelsIdle { quiet_ms: 500 },
                timeout_ms: Some(30_000),
            },
            Step::WaitForChange {
                watch: WatchKind::PixelsChanged { min_area_ratio: 0.05 },
                timeout_ms: Some(10_000),
            },
            Step::WaitForChange {
                watch: WatchKind::AxChanged,
                timeout_ms: Some(5_000),
            },
        ];
        for step in steps {
            assert_eq!(step.op(), "wait_for_change");
            let wire = serde_json::to_string(&step).unwrap();
            assert!(wire.contains("\"op\":\"wait_for_change\""), "{wire}");
            let back: Step = serde_json::from_str(&wire).unwrap();
            assert_eq!(back, step);
        }
    }
}

// ---------- ghost_display (additive RPCs, decision 0006) ----------

pub mod ghost_method {
    pub const CREATE: &str = "ghost_display.create";
    pub const ATTACH: &str = "ghost_display.attach";
    pub const DETACH: &str = "ghost_display.detach";
    pub const DESTROY: &str = "ghost_display.destroy";
    pub const STATUS: &str = "ghost_display.status";
}

pub mod ghost_codes {
    /// `CGVirtualDisplay` runtime classes or selectors are unavailable on this host OS.
    pub const UNSUPPORTED: i32 = 14;
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct GhostDisplayCreateParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hi_dpi: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_hz: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GhostAttachedWindow {
    pub window_id: u32,
    pub pid: i32,
    pub app_name: String,
    pub original_display_id: u32,
    pub original_frame: Rect,
    pub ghost_display_id: u32,
    pub attached_frame: Rect,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GhostDisplayInfo {
    pub display_id: u32,
    pub name: String,
    pub bounds: Rect,
    pub scale: f64,
    pub hi_dpi: bool,
    pub refresh_hz: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attached_windows: Vec<GhostAttachedWindow>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GhostDisplayAttachParams {
    pub target: String,
    #[serde(default)]
    pub window: WindowSel,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_id: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GhostDisplayAttachResult {
    pub attached: GhostAttachedWindow,
    pub display: GhostDisplayInfo,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct GhostDisplayDetachParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_id: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default)]
    pub window: WindowSel,
    #[serde(default)]
    pub all: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GhostRestoredWindow {
    pub window_id: u32,
    pub pid: i32,
    pub restored_frame: Rect,
    /// True if the window was still alive and moved back; false if already closed.
    pub moved: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct GhostDisplayDetachResult {
    pub restored: Vec<GhostRestoredWindow>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct GhostDisplayDestroyParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_id: Option<u32>,
    #[serde(default)]
    pub all: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct GhostDisplayDestroyResult {
    pub destroyed_displays: Vec<u32>,
    pub restored_windows: Vec<GhostRestoredWindow>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct GhostDisplayStatusResult {
    pub supported: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unsupported_reason: Option<String>,
    pub displays: Vec<GhostDisplayInfo>,
    pub attached: Vec<GhostAttachedWindow>,
    #[serde(default)]
    pub active_stream_watchers: usize,
    #[serde(default)]
    pub ocr_cache_hit_ratio: f64,
    #[serde(default)]
    pub ocr_area_savings_ratio: f64,
}

#[cfg(test)]
mod ghost_tests {
    use super::*;

    #[test]
    fn ghost_display_rpc_types_roundtrip() {
        let create = GhostDisplayCreateParams {
            name: Some("Axle Ghost".into()),
            width: Some(1920),
            height: Some(1080),
            hi_dpi: Some(true),
            refresh_hz: Some(60.0),
        };
        let v = serde_json::to_value(&create).unwrap();
        assert_eq!(
            serde_json::from_value::<GhostDisplayCreateParams>(v).unwrap(),
            create
        );

        // Empty JSON object deserializes cleanly with defaults (backward compatible).
        let def: GhostDisplayCreateParams = serde_json::from_str("{}").unwrap();
        assert_eq!(def, GhostDisplayCreateParams::default());

        let status = GhostDisplayStatusResult {
            supported: true,
            unsupported_reason: None,
            displays: vec![GhostDisplayInfo {
                display_id: 42,
                name: "Axle Ghost".into(),
                bounds: Rect::new(1920.0, 0.0, 1920.0, 1080.0),
                scale: 2.0,
                hi_dpi: true,
                refresh_hz: 60.0,
                attached_windows: vec![],
            }],
            attached: vec![],
            active_stream_watchers: 1,
            ocr_cache_hit_ratio: 0.75,
            ocr_area_savings_ratio: 0.88,
        };
        let s = serde_json::to_string(&status).unwrap();
        assert_eq!(
            serde_json::from_str::<GhostDisplayStatusResult>(&s).unwrap(),
            status
        );
    }
}
