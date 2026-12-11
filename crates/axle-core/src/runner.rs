//! Headless macOS VM runner model (`tart`) with preflight checks and strict
//! `PASS` / `FAIL` / `INVALID` verdict policy (Phase 5).
//!
//! Runs the exact signed `axle` binary inside an isolated macOS guest without adding
//! any new MCP tools.

use serde::{Deserialize, Serialize};

/// Final verdict of a VM gate run.
///
/// Separates `Invalid` (broken test environment, tainted input, missing grants, binary mismatch)
/// from `Fail` (clean environment, genuine gate regression) and `Pass`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum RunnerVerdict {
    Pass,
    Fail,
    Invalid,
}

impl RunnerVerdict {
    pub const fn as_str(self) -> &'static str {
        match self {
            RunnerVerdict::Pass => "PASS",
            RunnerVerdict::Fail => "FAIL",
            RunnerVerdict::Invalid => "INVALID",
        }
    }

    /// Exit code convention: `0` = PASS, `1` = FAIL, `2` = INVALID.
    pub const fn exit_code(self) -> i32 {
        match self {
            RunnerVerdict::Pass => 0,
            RunnerVerdict::Fail => 1,
            RunnerVerdict::Invalid => 2,
        }
    }
}

/// Guest VM preflight checklist evaluated before running `all-gates.sh`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuestPreflight {
    pub tart_installed: bool,
    pub vm_exists: bool,
    pub ssh_reachable: bool,
    pub accessibility_grant: bool,
    pub screen_recording_grant: bool,
    pub agent_socket_ready: bool,
    pub binary_sha256_match: bool,
    pub display_attached: bool,
}

impl GuestPreflight {
    pub fn failures(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if !self.tart_installed {
            out.push("tart_not_installed");
        }
        if !self.vm_exists {
            out.push("vm_not_found");
        }
        if !self.ssh_reachable {
            out.push("ssh_unreachable");
        }
        if !self.accessibility_grant {
            out.push("missing_accessibility_grant");
        }
        if !self.screen_recording_grant {
            out.push("missing_screen_recording_grant");
        }
        if !self.agent_socket_ready {
            out.push("agent_socket_not_ready");
        }
        if !self.binary_sha256_match {
            out.push("binary_sha256_mismatch");
        }
        if !self.display_attached {
            out.push("no_guest_display");
        }
        out
    }

    pub fn is_ok(&self) -> bool {
        self.failures().is_empty()
    }
}

/// Evaluate the final runner verdict from preflight, gate exit status, and taint state.
pub fn evaluate_runner_verdict(
    preflight: &GuestPreflight,
    gate_exit_code: Option<i32>,
    any_tainted: bool,
) -> RunnerVerdict {
    if !preflight.is_ok() || any_tainted {
        return RunnerVerdict::Invalid;
    }
    match gate_exit_code {
        Some(0) => RunnerVerdict::Pass,
        Some(_) => RunnerVerdict::Fail,
        None => RunnerVerdict::Invalid,
    }
}

/// Mandatory headless isolation arguments for `tart run`.
pub fn build_tart_run_args(vm_name: &str) -> Vec<String> {
    vec![
        "run".to_string(),
        "--no-graphics".to_string(),
        "--no-clipboard".to_string(),
        "--no-usb-accessories".to_string(),
        vm_name.to_string(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clean_preflight() -> GuestPreflight {
        GuestPreflight {
            tart_installed: true,
            vm_exists: true,
            ssh_reachable: true,
            accessibility_grant: true,
            screen_recording_grant: true,
            agent_socket_ready: true,
            binary_sha256_match: true,
            display_attached: true,
        }
    }

    #[test]
    fn tart_args_enforce_headless_clipboard_and_usb_isolation() {
        let args = build_tart_run_args("axle-macos-gate");
        assert_eq!(
            args,
            vec![
                "run",
                "--no-graphics",
                "--no-clipboard",
                "--no-usb-accessories",
                "axle-macos-gate"
            ]
        );
    }

    #[test]
    fn verdict_distinguishes_pass_fail_and_invalid() {
        let ok = clean_preflight();
        assert_eq!(evaluate_runner_verdict(&ok, Some(0), false), RunnerVerdict::Pass);
        assert_eq!(evaluate_runner_verdict(&ok, Some(1), false), RunnerVerdict::Fail);
        assert_eq!(
            evaluate_runner_verdict(&ok, Some(0), true),
            RunnerVerdict::Invalid
        );
        assert_eq!(evaluate_runner_verdict(&ok, None, false), RunnerVerdict::Invalid);

        let mut bad_hash = ok.clone();
        bad_hash.binary_sha256_match = false;
        assert_eq!(bad_hash.failures(), vec!["binary_sha256_mismatch"]);
        assert_eq!(
            evaluate_runner_verdict(&bad_hash, Some(0), false),
            RunnerVerdict::Invalid
        );
    }
}
