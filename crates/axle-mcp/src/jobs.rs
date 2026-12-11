//! Pure-std async background job registry, MCP Tasks (`2025-11-25`), and Unix socket wakeup for `axle-mcp`.

use crate::Output;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Upper bound for a single `wait` hold (matches Anthropic's 600s `max_wait_seconds`).
pub const MAX_WAIT_MS: u64 = 600_000;
/// Default retention TTL for finished tasks (30 minutes).
pub const DEFAULT_TASK_TTL_MS: u64 = 30 * 60 * 1_000;
/// Suggested client poll interval for MCP Tasks (`2025-11-25`).
pub const DEFAULT_POLL_INTERVAL_MS: u64 = 1_500;
const MAX_RETAINED_JOBS: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobStatus {
    Working,
    Completed,
    Failed,
    Cancelled,
}

impl JobStatus {
    pub fn as_mcp_str(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn as_tool_str(self) -> &'static str {
        match self {
            Self::Working => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Working)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchMode {
    GraceWindow { grace_ms: u64 },
    McpTask { ttl_ms: u64 },
}

#[derive(Debug)]
pub enum LaunchOutcome {
    Immediate(Output),
    Promoted(JobSnapshot),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobSnapshot {
    pub id: String,
    pub tool: String,
    pub summary: String,
    pub status: JobStatus,
    pub status_message: String,
    pub elapsed_ms: u64,
    pub created_at: String,
    pub last_updated_at: String,
    pub ttl_ms: u64,
    pub is_error: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<Vec<Value>>,
}

impl JobSnapshot {
    pub fn to_mcp_task_json(&self) -> Value {
        json!({
            "taskId": self.id,
            "status": self.status.as_mcp_str(),
            "statusMessage": self.status_message,
            "createdAt": self.created_at,
            "lastUpdatedAt": self.last_updated_at,
            "ttl": self.ttl_ms,
            "pollInterval": DEFAULT_POLL_INTERVAL_MS,
        })
    }

    /// Clean, untrusted-output-free first running result for inline MCP responses.
    pub fn format_running_handle(&self) -> Output {
        Output {
            content: vec![json!({
                "type": "text",
                "text": format!(
                    "[status=running | job_id={} | tool={} | elapsed={}ms]\nBackground axle job {} is still running. Keep working on other tasks, or collect it via run(job_action=\"wait\"|\"read\"|\"cancel\", job_id=\"{}\") or reactive wakeup: axle job wait {}",
                    self.id, self.tool, self.elapsed_ms, self.id, self.id, self.id
                )
            })],
            is_error: false,
        }
    }

    pub fn joined_text(&self) -> String {
        self.content
            .as_ref()
            .map(|blocks| {
                blocks
                    .iter()
                    .filter_map(|b| b.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_else(|| self.status_message.clone())
    }
}

#[derive(Debug, Clone)]
pub struct JobWaitOutcome {
    pub snapshot: JobSnapshot,
    pub waited_ms: u64,
}

pub type StatusNotifier = Arc<dyn Fn(&JobSnapshot) + Send + Sync>;
pub type CancelHook = Arc<dyn Fn() + Send + Sync>;

enum JobState {
    Working {
        last_updated_at: String,
    },
    Finished {
        content: Vec<Value>,
        is_error: bool,
        duration_ms: u64,
        delivered: bool,
        finished_at: Instant,
        last_updated_at: String,
    },
    Cancelled {
        message: String,
        duration_ms: u64,
        delivered: bool,
        finished_at: Instant,
        last_updated_at: String,
    },
}

struct JobEntry {
    id: String,
    tool: String,
    summary: String,
    created_instant: Instant,
    created_at: String,
    ttl_ms: u64,
    emit_mcp_status: bool,
    cancel_flag: Arc<AtomicBool>,
    cancel_hook: Option<CancelHook>,
    state: Mutex<JobState>,
    done: Condvar,
}

impl JobEntry {
    fn snapshot(&self, include_content: bool) -> JobSnapshot {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let elapsed_ms = self.created_instant.elapsed().as_millis() as u64;
        match &*guard {
            JobState::Working { last_updated_at } => JobSnapshot {
                id: self.id.clone(),
                tool: self.tool.clone(),
                summary: self.summary.clone(),
                status: JobStatus::Working,
                status_message: format!("Job {} is still running.", self.id),
                elapsed_ms,
                created_at: self.created_at.clone(),
                last_updated_at: last_updated_at.clone(),
                ttl_ms: self.ttl_ms,
                is_error: false,
                content: None,
            },
            JobState::Finished {
                content,
                is_error,
                duration_ms,
                last_updated_at,
                ..
            } => JobSnapshot {
                id: self.id.clone(),
                tool: self.tool.clone(),
                summary: self.summary.clone(),
                status: if *is_error {
                    JobStatus::Failed
                } else {
                    JobStatus::Completed
                },
                status_message: if *is_error {
                    format!("Job {} failed after {}ms.", self.id, duration_ms)
                } else {
                    format!("Job {} completed in {}ms.", self.id, duration_ms)
                },
                elapsed_ms: *duration_ms,
                created_at: self.created_at.clone(),
                last_updated_at: last_updated_at.clone(),
                ttl_ms: self.ttl_ms,
                is_error: *is_error,
                content: include_content.then(|| content.clone()),
            },
            JobState::Cancelled {
                message,
                duration_ms,
                last_updated_at,
                ..
            } => JobSnapshot {
                id: self.id.clone(),
                tool: self.tool.clone(),
                summary: self.summary.clone(),
                status: JobStatus::Cancelled,
                status_message: message.clone(),
                elapsed_ms: *duration_ms,
                created_at: self.created_at.clone(),
                last_updated_at: last_updated_at.clone(),
                ttl_ms: self.ttl_ms,
                is_error: true,
                content: include_content.then(|| vec![json!({"type": "text", "text": message})]),
            },
        }
    }

    fn take_output_if_terminal(&self) -> Option<Output> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match &*guard {
            JobState::Working { .. } => None,
            JobState::Finished {
                content, is_error, ..
            } => Some(Output {
                content: content.clone(),
                is_error: *is_error,
            }),
            JobState::Cancelled { message, .. } => Some(Output {
                content: vec![json!({"type": "text", "text": message})],
                is_error: true,
            }),
        }
    }

    fn is_expired(&self, now: Instant) -> bool {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match &*guard {
            JobState::Working { .. } => false,
            JobState::Finished { finished_at, .. } | JobState::Cancelled { finished_at, .. } => {
                now.saturating_duration_since(*finished_at) >= Duration::from_millis(self.ttl_ms)
            }
        }
    }
}

/// Thread-safe pure-`std` async job registry for `axle-mcp`.
pub struct JobRegistry {
    jobs: Mutex<HashMap<String, Arc<JobEntry>>>,
    next_seq: AtomicUsize,
    pid: u32,
    notifier: Mutex<Option<StatusNotifier>>,
}

impl JobRegistry {
    pub fn new() -> Self {
        Self {
            jobs: Mutex::new(HashMap::new()),
            next_seq: AtomicUsize::new(1),
            pid: std::process::id(),
            notifier: Mutex::new(None),
        }
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn set_status_notifier(&self, notifier: StatusNotifier) {
        *self.notifier.lock().unwrap_or_else(|e| e.into_inner()) = Some(notifier);
    }

    pub fn clear_status_notifier(&self) {
        *self.notifier.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    fn allocate_id(&self) -> String {
        let seq = self.next_seq.fetch_add(1, Ordering::SeqCst);
        format!("ax{seq}-{}", self.pid)
    }

    fn prune_locked(&self, map: &mut HashMap<String, Arc<JobEntry>>) {
        let now = Instant::now();
        map.retain(|_, entry| !entry.is_expired(now));
        if map.len() <= MAX_RETAINED_JOBS {
            return;
        }
        let mut terminal: Vec<(String, Instant)> =
            map.iter()
                .filter_map(|(k, v)| {
                    let guard = v.state.lock().unwrap_or_else(|e| e.into_inner());
                    match &*guard {
                        JobState::Working { .. } => None,
                        JobState::Finished { finished_at, .. }
                        | JobState::Cancelled { finished_at, .. } => Some((k.clone(), *finished_at)),
                    }
                })
                .collect();
        terminal.sort_by_key(|(_, ts)| *ts);
        let overflow = map.len().saturating_sub(MAX_RETAINED_JOBS);
        for (id, _) in terminal.into_iter().take(overflow) {
            map.remove(&id);
        }
    }

    /// Launch work on a background thread; wait up to `grace_ms` before promoting.
    pub fn launch<F>(
        self: &Arc<Self>,
        tool: &str,
        summary: String,
        mode: LaunchMode,
        cancel_hook: Option<CancelHook>,
        work: F,
    ) -> LaunchOutcome
    where
        F: FnOnce(Arc<AtomicBool>) -> Output + Send + 'static,
    {
        let id = self.allocate_id();
        let now_iso = now_iso8601_utc();
        let (ttl_ms, emit_mcp_status, grace_ms) = match mode {
            LaunchMode::GraceWindow { grace_ms } => (DEFAULT_TASK_TTL_MS, false, grace_ms),
            LaunchMode::McpTask { ttl_ms } => (ttl_ms.max(1_000), true, 0),
        };
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let entry = Arc::new(JobEntry {
            id: id.clone(),
            tool: tool.to_owned(),
            summary: compact_summary(&summary),
            created_instant: Instant::now(),
            created_at: now_iso.clone(),
            ttl_ms,
            emit_mcp_status,
            cancel_flag: Arc::clone(&cancel_flag),
            cancel_hook,
            state: Mutex::new(JobState::Working {
                last_updated_at: now_iso,
            }),
            done: Condvar::new(),
        });

        let entry_bg = Arc::clone(&entry);
        let reg_bg = Arc::clone(self);
        std::thread::spawn(move || {
            let output = work(cancel_flag);
            let duration_ms = entry_bg.created_instant.elapsed().as_millis() as u64;
            let finished_at = Instant::now();
            let updated_iso = now_iso8601_utc();

            let transitioned = {
                let mut guard = entry_bg.state.lock().unwrap_or_else(|e| e.into_inner());
                if matches!(*guard, JobState::Working { .. }) {
                    *guard = JobState::Finished {
                        content: output.content,
                        is_error: output.is_error,
                        duration_ms,
                        delivered: false,
                        finished_at,
                        last_updated_at: updated_iso,
                    };
                    true
                } else {
                    false
                }
            };
            if transitioned {
                entry_bg.done.notify_all();
                if entry_bg.emit_mcp_status {
                    let cb = reg_bg.notifier.lock().unwrap_or_else(|e| e.into_inner()).clone();
                    if let Some(notify_fn) = cb {
                        let snap = entry_bg.snapshot(false);
                        notify_fn(&snap);
                    }
                }
            }
        });

        if grace_ms > 0 {
            let deadline = Instant::now() + Duration::from_millis(grace_ms);
            let mut guard = entry.state.lock().unwrap_or_else(|e| e.into_inner());
            while matches!(*guard, JobState::Working { .. }) {
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                let (next_guard, _) = entry
                    .done
                    .wait_timeout(guard, deadline.saturating_duration_since(now))
                    .unwrap_or_else(|e| e.into_inner());
                guard = next_guard;
            }
            drop(guard);
            if let Some(out) = entry.take_output_if_terminal() {
                return LaunchOutcome::Immediate(out);
            }
        }

        {
            let mut map = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
            self.prune_locked(&mut map);
            map.insert(id, Arc::clone(&entry));
        }

        if matches!(mode, LaunchMode::GraceWindow { grace_ms } if grace_ms > 0) {
            if let Some(out) = entry.take_output_if_terminal() {
                self.jobs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&entry.id);
                return LaunchOutcome::Immediate(out);
            }
        }

        LaunchOutcome::Promoted(entry.snapshot(false))
    }

    pub fn get(&self, id: &str, include_content: bool) -> Option<JobSnapshot> {
        let entry = self
            .jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .cloned()?;
        Some(entry.snapshot(include_content))
    }

    pub fn list(&self) -> Vec<JobSnapshot> {
        let entries: Vec<Arc<JobEntry>> = {
            let mut map = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
            self.prune_locked(&mut map);
            map.values().cloned().collect()
        };
        let mut out: Vec<JobSnapshot> = entries.into_iter().map(|e| e.snapshot(false)).collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out
    }

    pub fn read_delta(&self, id: &str) -> Result<Output, String> {
        let entry = self
            .jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .cloned()
            .ok_or_else(|| format!("unknown job '{id}'"))?;

        let mut guard = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        match &mut *guard {
            JobState::Working { .. } => {
                let elapsed = entry.created_instant.elapsed().as_millis() as u64;
                Ok(Output {
                    content: vec![json!({
                        "type": "text",
                        "text": format!(
                            "[status=running | job_id={} | tool={} | elapsed={}ms]\nJob {} is still running.",
                            entry.id, entry.tool, elapsed, entry.id
                        )
                    })],
                    is_error: false,
                })
            }
            JobState::Finished {
                content,
                is_error,
                duration_ms,
                delivered,
                ..
            } => {
                let status = if *is_error { "failed" } else { "completed" };
                if *delivered {
                    Ok(Output {
                        content: vec![json!({
                            "type": "text",
                            "text": format!(
                                "[status={status} | job_id={} | duration={}ms]\nJob {} already finished (output previously delivered).",
                                entry.id, duration_ms, entry.id
                            )
                        })],
                        is_error: *is_error,
                    })
                } else {
                    *delivered = true;
                    let mut out = vec![json!({
                        "type": "text",
                        "text": format!("[status={status} | job_id={} | duration={}ms]", entry.id, duration_ms)
                    })];
                    out.extend(content.iter().cloned());
                    Ok(Output {
                        content: out,
                        is_error: *is_error,
                    })
                }
            }
            JobState::Cancelled {
                message,
                duration_ms,
                delivered,
                ..
            } => {
                *delivered = true;
                Ok(Output {
                    content: vec![json!({
                        "type": "text",
                        "text": format!("[status=failed | job_id={} | duration={}ms]\n{message}", entry.id, duration_ms)
                    })],
                    is_error: true,
                })
            }
        }
    }

    pub fn wait(&self, id: &str, timeout_ms: u64) -> Result<JobWaitOutcome, String> {
        let entry = self
            .jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .cloned()
            .ok_or_else(|| format!("unknown job '{id}'"))?;

        let capped = timeout_ms.clamp(50, MAX_WAIT_MS);
        let started = Instant::now();
        let deadline = started + Duration::from_millis(capped);

        let mut guard = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        while matches!(*guard, JobState::Working { .. }) {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (next_guard, _) = entry
                .done
                .wait_timeout(guard, deadline.saturating_duration_since(now))
                .unwrap_or_else(|e| e.into_inner());
            guard = next_guard;
        }
        match &mut *guard {
            JobState::Finished { delivered, .. } | JobState::Cancelled { delivered, .. } => {
                *delivered = true;
            }
            JobState::Working { .. } => {}
        }
        drop(guard);

        Ok(JobWaitOutcome {
            snapshot: entry.snapshot(true),
            waited_ms: started.elapsed().as_millis() as u64,
        })
    }

    pub fn format_wait_output(outcome: &JobWaitOutcome) -> Output {
        let snap = &outcome.snapshot;
        match snap.status {
            JobStatus::Working => {
                let secs = outcome.waited_ms / 1000;
                Output {
                    content: vec![json!({
                        "type": "text",
                        "text": format!(
                            "[status=running | job_id={} | waited={}ms | elapsed={}ms]\nNo news. The wait ended after {secs} seconds.",
                            snap.id, outcome.waited_ms, snap.elapsed_ms
                        )
                    })],
                    is_error: false,
                }
            }
            JobStatus::Completed | JobStatus::Failed | JobStatus::Cancelled => {
                let mut blocks = vec![json!({
                    "type": "text",
                    "text": format!(
                        "[status={} | job_id={} | waited={}ms | duration={}ms]",
                        snap.status.as_tool_str(),
                        snap.id,
                        outcome.waited_ms,
                        snap.elapsed_ms
                    )
                })];
                if let Some(content) = &snap.content {
                    blocks.extend(content.iter().cloned());
                } else {
                    blocks.push(json!({"type": "text", "text": snap.status_message}));
                }
                Output {
                    content: blocks,
                    is_error: snap.is_error,
                }
            }
        }
    }

    pub fn cancel(&self, id: &str) -> Result<JobSnapshot, String> {
        let entry = self
            .jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .cloned()
            .ok_or_else(|| format!("unknown job '{id}'"))?;

        let transitioned = {
            let mut guard = entry.state.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(*guard, JobState::Working { .. }) {
                let duration_ms = entry.created_instant.elapsed().as_millis() as u64;
                let msg = format!(
                    "Job {} was stopped before it finished. Its outcome is unknown.",
                    entry.id
                );
                *guard = JobState::Cancelled {
                    message: msg,
                    duration_ms,
                    delivered: false,
                    finished_at: Instant::now(),
                    last_updated_at: now_iso8601_utc(),
                };
                true
            } else {
                false
            }
        };

        if !transitioned {
            let snap = entry.snapshot(false);
            return Err(format!(
                "job '{}' is already terminal ({})",
                id,
                snap.status.as_mcp_str()
            ));
        }

        entry.cancel_flag.store(true, Ordering::SeqCst);
        if let Some(hook) = &entry.cancel_hook {
            hook();
        }
        entry.done.notify_all();
        if entry.emit_mcp_status {
            let cb = self.notifier.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if let Some(notify_fn) = cb {
                let snap = entry.snapshot(false);
                notify_fn(&snap);
            }
        }
        Ok(entry.snapshot(true))
    }

    pub fn cancel_all(&self) {
        let entries: Vec<Arc<JobEntry>> = self
            .jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        for entry in entries {
            let mut guard = entry.state.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(*guard, JobState::Working { .. }) {
                let duration_ms = entry.created_instant.elapsed().as_millis() as u64;
                *guard = JobState::Cancelled {
                    message: format!(
                        "Job {} was stopped before it finished. Its outcome is unknown.",
                        entry.id
                    ),
                    duration_ms,
                    delivered: false,
                    finished_at: Instant::now(),
                    last_updated_at: now_iso8601_utc(),
                };
                drop(guard);
                entry.cancel_flag.store(true, Ordering::SeqCst);
                if let Some(hook) = &entry.cancel_hook {
                    hook();
                }
                entry.done.notify_all();
            }
        }
    }
}

impl Default for JobRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for JobRegistry {
    fn drop(&mut self) {
        self.cancel_all();
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum WakeupRequest {
    Wait { id: String, timeout_ms: u64 },
    Status { id: String },
    Cancel { id: String },
    List,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WakeupResponse {
    Job { job: JobSnapshot, waited_ms: u64 },
    List { jobs: Vec<JobSnapshot> },
    Error { error: String },
}

pub fn socket_dir() -> PathBuf {
    if let Ok(override_dir) = std::env::var("AXLE_SOCKET_DIR") {
        if !override_dir.trim().is_empty() {
            return PathBuf::from(override_dir);
        }
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_owned());
    PathBuf::from(home).join("Library/Caches/axle/sockets")
}

pub fn socket_path_for_pid(dir: &Path, pid: u32) -> PathBuf {
    dir.join(format!("mcp-{pid}.sock"))
}

pub struct WakeupServerGuard {
    socket_path: PathBuf,
    stop: Arc<AtomicBool>,
}

impl Drop for WakeupServerGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&self.socket_path);
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

pub fn start_wakeup_server_in(
    dir: PathBuf,
    jobs: Arc<JobRegistry>,
) -> std::io::Result<WakeupServerGuard> {
    std::fs::create_dir_all(&dir)?;
    let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    prune_stale_sockets(&dir);

    let sock_path = socket_path_for_pid(&dir, jobs.pid());
    if sock_path.exists() {
        let _ = std::fs::remove_file(&sock_path);
    }
    let listener = UnixListener::bind(&sock_path)?;
    let _ = std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600));

    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    std::thread::spawn(move || {
        for incoming in listener.incoming() {
            if stop_bg.load(Ordering::SeqCst) {
                break;
            }
            let Ok(stream) = incoming else { break };
            let jobs_c = Arc::clone(&jobs);
            std::thread::spawn(move || {
                let _ = handle_wakeup_client(stream, &jobs_c);
            });
        }
    });

    Ok(WakeupServerGuard {
        socket_path: sock_path,
        stop,
    })
}

pub fn start_wakeup_server(jobs: Arc<JobRegistry>) -> std::io::Result<WakeupServerGuard> {
    start_wakeup_server_in(socket_dir(), jobs)
}

fn handle_wakeup_client(mut stream: UnixStream, jobs: &JobRegistry) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(());
    }
    let resp = match serde_json::from_str::<WakeupRequest>(line.trim()) {
        Ok(WakeupRequest::Wait { id, timeout_ms }) => match jobs.wait(&id, timeout_ms) {
            Ok(outcome) => WakeupResponse::Job {
                job: outcome.snapshot,
                waited_ms: outcome.waited_ms,
            },
            Err(error) => WakeupResponse::Error { error },
        },
        Ok(WakeupRequest::Status { id }) => match jobs.get(&id, true) {
            Some(job) => WakeupResponse::Job { job, waited_ms: 0 },
            None => WakeupResponse::Error {
                error: format!("unknown job '{id}'"),
            },
        },
        Ok(WakeupRequest::Cancel { id }) => match jobs.cancel(&id) {
            Ok(job) => WakeupResponse::Job { job, waited_ms: 0 },
            Err(error) => WakeupResponse::Error { error },
        },
        Ok(WakeupRequest::List) => WakeupResponse::List { jobs: jobs.list() },
        Err(err) => WakeupResponse::Error {
            error: format!("invalid wakeup request: {err}"),
        },
    };
    let mut bytes = serde_json::to_vec(&resp).unwrap_or_else(|_| b"{}".to_vec());
    bytes.push(b'\n');
    stream.write_all(&bytes)?;
    stream.flush()
}

fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    // SAFETY: kill with signal 0 only checks process existence.
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

fn parse_job_pid(id: &str) -> Option<u32> {
    let (_, tail) = id.rsplit_once('-')?;
    tail.parse::<u32>().ok()
}

fn prune_stale_sockets(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if let Some(pid) = name
            .strip_prefix("mcp-")
            .and_then(|s| s.strip_suffix(".sock"))
            .and_then(|s| s.parse::<u32>().ok())
        {
            if !is_pid_alive(pid) {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

fn live_sockets(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if let Some(pid) = name
            .strip_prefix("mcp-")
            .and_then(|s| s.strip_suffix(".sock"))
            .and_then(|s| s.parse::<u32>().ok())
        {
            if is_pid_alive(pid) {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

fn send_request(sock: &Path, req: &WakeupRequest) -> Result<WakeupResponse, String> {
    let mut stream = UnixStream::connect(sock)
        .map_err(|e| format!("failed connecting to {}: {e}", sock.display()))?;
    let mut bytes = serde_json::to_vec(req).map_err(|e| format!("encode error: {e}"))?;
    bytes.push(b'\n');
    stream
        .write_all(&bytes)
        .map_err(|e| format!("write error: {e}"))?;
    stream.flush().map_err(|e| format!("flush error: {e}"))?;

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let n = reader
        .read_line(&mut line)
        .map_err(|e| format!("read error: {e}"))?;
    if n == 0 {
        return Err("wakeup socket closed before responding".to_owned());
    }
    serde_json::from_str(line.trim()).map_err(|e| format!("decode error: {e}"))
}

fn request_for_job_in(dir: &Path, job_id: &str, req: &WakeupRequest) -> Result<WakeupResponse, String> {
    if let Some(pid) = parse_job_pid(job_id) {
        let direct = socket_path_for_pid(dir, pid);
        if direct.exists() {
            return send_request(&direct, req);
        }
    }
    let sockets = live_sockets(dir);
    if sockets.is_empty() {
        return Err(format!("no live axle-mcp server found in {}", dir.display()));
    }
    for sock in sockets {
        if let Ok(resp) = send_request(&sock, req) {
            if !matches!(resp, WakeupResponse::Error { .. }) {
                return Ok(resp);
            }
        }
    }
    Err(format!("job '{job_id}' not found on any live axle-mcp server"))
}

pub fn client_wait_job(dir: &Path, job_id: &str, timeout_ms: u64) -> Result<(JobSnapshot, u64), String> {
    match request_for_job_in(
        dir,
        job_id,
        &WakeupRequest::Wait {
            id: job_id.to_owned(),
            timeout_ms: timeout_ms.clamp(50, MAX_WAIT_MS),
        },
    )? {
        WakeupResponse::Job { job, waited_ms } => Ok((job, waited_ms)),
        WakeupResponse::Error { error } => Err(error),
        WakeupResponse::List { .. } => Err("unexpected list response".to_owned()),
    }
}

pub fn client_job_status(dir: &Path, job_id: &str) -> Result<JobSnapshot, String> {
    match request_for_job_in(
        dir,
        job_id,
        &WakeupRequest::Status {
            id: job_id.to_owned(),
        },
    )? {
        WakeupResponse::Job { job, .. } => Ok(job),
        WakeupResponse::Error { error } => Err(error),
        WakeupResponse::List { .. } => Err("unexpected list response".to_owned()),
    }
}

pub fn client_cancel_job(dir: &Path, job_id: &str) -> Result<JobSnapshot, String> {
    match request_for_job_in(
        dir,
        job_id,
        &WakeupRequest::Cancel {
            id: job_id.to_owned(),
        },
    )? {
        WakeupResponse::Job { job, .. } => Ok(job),
        WakeupResponse::Error { error } => Err(error),
        WakeupResponse::List { .. } => Err("unexpected list response".to_owned()),
    }
}

pub fn client_list_jobs(dir: &Path) -> Vec<JobSnapshot> {
    let mut all = Vec::new();
    for sock in live_sockets(dir) {
        if let Ok(WakeupResponse::List { jobs }) = send_request(&sock, &WakeupRequest::List) {
            all.extend(jobs);
        }
    }
    all.sort_by(|a, b| a.id.cmp(&b.id));
    all
}

pub fn cli_exit_code(status: JobStatus) -> u8 {
    match status {
        JobStatus::Completed => 0,
        JobStatus::Working => 124,
        JobStatus::Failed | JobStatus::Cancelled => 1,
    }
}

fn compact_summary(raw: &str) -> String {
    let single: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    const LIMIT: usize = 80;
    if single.chars().count() <= LIMIT {
        single
    } else {
        let truncated: String = single.chars().take(LIMIT - 3).collect();
        format!("{truncated}...")
    }
}

fn now_iso8601_utc() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_job_completes_inline_and_slow_job_promotes_and_wakes_over_socket() {
        let dir = std::env::temp_dir().join(format!("axle-wakeup-test-{}", std::process::id()));
        let reg = Arc::new(JobRegistry::new());
        let _guard = start_wakeup_server_in(dir.clone(), Arc::clone(&reg)).expect("wakeup server");

        let fast = reg.launch(
            "run",
            "fast script".into(),
            LaunchMode::GraceWindow { grace_ms: 500 },
            None,
            |_| Output {
                content: vec![json!({"type": "text", "text": "FAST_OK"})],
                is_error: false,
            },
        );
        match fast {
            LaunchOutcome::Immediate(out) => assert_eq!(out.joined_text(), "FAST_OK"),
            LaunchOutcome::Promoted(_) => panic!("fast job should not promote"),
        }

        let slow = reg.launch(
            "run",
            "slow script".into(),
            LaunchMode::GraceWindow { grace_ms: 30 },
            None,
            |_| {
                std::thread::sleep(Duration::from_millis(120));
                Output {
                    content: vec![json!({"type": "text", "text": "AXLE_ASYNC_DONE"})],
                    is_error: false,
                }
            },
        );
        let snap = match slow {
            LaunchOutcome::Promoted(s) => s,
            LaunchOutcome::Immediate(_) => panic!("slow job should promote"),
        };
        assert_eq!(snap.status, JobStatus::Working);
        assert!(
            snap.content.is_none(),
            "first running handle must contain zero app data"
        );

        let (waited, waited_ms) = client_wait_job(&dir, &snap.id, 5_000).expect("client_wait_job");
        assert_eq!(waited.status, JobStatus::Completed);
        assert!(waited.joined_text().contains("AXLE_ASYNC_DONE"));
        assert!(waited_ms < 2_000);

        let second = reg.read_delta(&snap.id).expect("read_delta");
        assert!(second.joined_text().contains("previously delivered"));

        drop(_guard);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancel_sets_flag_runs_hook_and_marks_cancelled() {
        let reg = Arc::new(JobRegistry::new());
        let hook_fired = Arc::new(AtomicBool::new(false));
        let hook_clone = Arc::clone(&hook_fired);
        let outcome = reg.launch(
            "run",
            "cancel me".into(),
            LaunchMode::GraceWindow { grace_ms: 0 },
            Some(Arc::new(move || {
                hook_clone.store(true, Ordering::SeqCst);
            })),
            |cancelled| {
                while !cancelled.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Output {
                    content: vec![json!({"type": "text", "text": "stopped"})],
                    is_error: true,
                }
            },
        );
        let snap = match outcome {
            LaunchOutcome::Promoted(s) => s,
            LaunchOutcome::Immediate(_) => panic!("expected promoted"),
        };
        let cancelled = reg.cancel(&snap.id).expect("cancel");
        assert_eq!(cancelled.status, JobStatus::Cancelled);
        assert!(cancelled.status_message.contains("stopped before it finished"));
        assert!(hook_fired.load(Ordering::SeqCst));
    }
}
