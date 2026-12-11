//! Protocol parameter and result types for all Axle RPC methods.

use axle_core::execution::ExecutionPolicy;
use axle_core::integrity::{BatchIntegrity, BatchOutcome, InterruptedStep};
use axle_core::verify::StepVerification;
use axle_core::watch::WatchKind;
use axle_core::{Fingerprint, Node, Rect, Resolved};
use serde::{Deserialize, Serialize};

use crate::rpc::RpcError;

#[derive(Debug, Clone, Serialize, Deserialize)]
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
