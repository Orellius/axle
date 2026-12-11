//! JSON-RPC 2.0 over a Unix domain socket between `Axle.app` (the agent) and the CLI / MCP server.
//!
//! Each message is one JSON line terminated by `\n`. The socket lives at
//! `~/Library/Caches/axle/agent.sock` with mode `0600`.
//!
//! `PROTOCOL_VERSION` bumps on any breaking wire change. Both sides check it on `hello`.

mod client;
mod ghost;
pub mod paths;
mod rpc;
mod types;

pub use axle_core::execution::{BackgroundBackend, ExecutionPolicy, ExecutionState, NativeEffect};
pub use axle_core::integrity::{BatchIntegrity, BatchOutcome, InterruptedStep, StepEffect, StepPhase};
pub use axle_core::verify::{NextCall, StepVerification, VerificationStatus};
pub use axle_core::watch::{ActiveWatcherSummary, WatchKind};
pub use axle_core::{Fingerprint, Node, Rect, ResolveError, Resolved};

pub const PROTOCOL_VERSION: u32 = 4;

pub use client::{Client, ClientError};
pub use ghost::{
    ghost_codes, ghost_method, GhostAttachedWindow, GhostDisplayAttachParams, GhostDisplayAttachResult,
    GhostDisplayCreateParams, GhostDisplayDestroyParams, GhostDisplayDestroyResult,
    GhostDisplayDetachParams, GhostDisplayDetachResult, GhostDisplayInfo, GhostDisplayStatusResult,
    GhostRestoredWindow,
};
pub use rpc::{codes, method, write_line, Request, Response, RpcError};
pub use types::{
    ActParams, ActResult, AppEntry, AppInfo, AppWindow, AppsResult, Button, CaptureParams,
    CaptureResult, Caret, Direction, Display, Grants, Hello, ImageFormat, MarkBox, OcrLine, OcrParams,
    OcrResult, OpenParams, OpenResult, Pixels, PolicyEntry, PolicyResult, Popup, Query, ScriptParams,
    ScriptResult, Settle, SettleParams, SettleResult, Snapshot, Step, StepResult, StopResult, Target,
    TextTarget, TreeParams, WindowInfo, WindowSel,
};
