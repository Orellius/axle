//! axle-core: the pure half of axle. No macOS calls, so everything here is unit-tested on
//! JSON fixtures without grants or a GUI.

pub mod custom;
pub mod diff;
pub mod input;
pub mod node;
pub mod ocr_cache;
pub mod page;
pub mod policy;
pub mod prefs;
pub mod query;
pub mod readtext;
pub mod resolve;
pub mod serialize;
pub mod verify;
pub mod watch;
pub mod workflow;

pub use node::{flatten, Flat, Node, Rect};
pub use resolve::{resolve, Fingerprint, ResolveError, Resolved};
pub use verify::{ActionKind, DiffSummary, NextCall, StepEvidence, StepVerification, TargetKind, VerificationStatus};
pub use watch::{ActiveWatcherSummary, WatchKind};

#[cfg(test)]
mod tests;
