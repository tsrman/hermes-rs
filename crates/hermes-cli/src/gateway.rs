//! `hsr gateway run`: local HTTP/SSE Runs API server compatible with Hermes's `platforms.api_server`
//! contract (used by AurumAI's `hermes-relay` and other programmatic orchestrators).
//!
//! Endpoints:
//! - `GET  /health`                  — unauthenticated liveness check (`200 {"status":"ok"}`)
//! - `POST /v1/runs`                 — queue & start an async run (`{input, session_id?, conversation_history?, instructions?}`)
//! - `GET  /v1/runs/{run_id}`        — current status, output, and token usage
//! - `GET  /v1/runs/{run_id}/events` — SSE stream with full replay from start + `: keepalive`
//! - `POST /v1/runs/{run_id}/stop`   — cooperatively stop an active run
//! - `POST /v1/runs/{run_id}/clarify`— answer a pending `clarify.request` (`409` if already settled)

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use clap::{Args, Subcommand};
use hermes_runtime::config::{load_chat_settings, ApiServerSettings};
use hermes_runtime::mcp::McpPool;
use hermes_runtime::turn::{
    until_cancelled, ApprovalAction, ApprovalDecision, ApprovalRequest, CallerCompaction,
    TurnEvent, TurnHistory,
};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{oneshot, Mutex as AsyncMutex, Notify, Semaphore};

use crate::chat::{self, GatewayTurnStatus};

const MIN_API_KEY_LEN: usize = 16;
const MAX_REQUEST_LINE_BYTES: usize = 8 * 1024;
const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;
const MAX_HTTP_BODY_BYTES: usize = 8 * 1024 * 1024;
const MAX_CHUNK_LINE_BYTES: usize = 1024;
const MAX_TRAILER_BYTES: usize = 4 * 1024;
const MAX_TRAILER_LINES: usize = 32;
const MAX_RETAINED_RUNS: usize = 128;
const MAX_PENDING_RUNS: usize = 128;
const MAX_RETAINED_SESSIONS: usize = 128;
const MAX_RETAINED_RESPONSES: usize = 256;
const MAX_EVENTS_PER_RUN: usize = 2000;
/// The event that carries a piece of the answer's text.
const MESSAGE_DELTA: &str = "message.delta";
const DELTA_INTERVAL: Duration = Duration::from_millis(50);
const MAX_CONCURRENT_CONNECTIONS: usize = 128;
/// Enough slots that a burst of real clients never fills them, and that under a flood the oldest
/// one evicted has had far longer than a request head needs. Below the usual 1024 open files.
const MAX_PRE_AUTH_CONNECTIONS: usize = 512;
const MAX_CONCURRENT_RUNS: usize = 10;
const HTTP_HEADER_TIMEOUT_SECS: u64 = 5;
const HTTP_BODY_TIMEOUT_SECS: u64 = 30;
const HTTP_WRITE_TIMEOUT_SECS: u64 = 15;
const EARLY_DRAIN_MAX_BYTES: usize = MAX_HTTP_BODY_BYTES;
const EARLY_DRAIN_TIMEOUT_MS: u64 = 1000;
const MAX_EARLY_DRAINS: usize = 64;
const ACCEPT_ERROR_BACKOFF_MS: u64 = 50;
const GATEWAY_DRAIN_TIMEOUT_SECS: u64 = 30;
pub(crate) const SSE_KEEPALIVE_SECS: u64 = 15;

#[derive(Subcommand)]
pub enum Command {
    /// Start the local gateway HTTP Runs API (`platforms.api_server`).
    Run(RunArgs),
}

#[derive(Args, Default)]
pub struct RunArgs {
    /// Override bind host (defaults to `platforms.api_server.extra.host` or `127.0.0.1`).
    #[arg(long)]
    pub host: Option<String>,
    /// Override bind port (defaults to `platforms.api_server.extra.port` or `8642`).
    #[arg(long)]
    pub port: Option<u16>,
    /// Override Bearer API key (defaults to `platforms.api_server.extra.key`).
    #[arg(long, hide_env_values = true)]
    pub key: Option<String>,
    /// Run only one gateway platform (`api`, `telegram`, `discord`, or `slack`); omit to run all enabled platforms.
    #[arg(long)]
    pub only: Option<String>,
}

struct PreAuthEntry {
    id: u64,
    ip: std::net::IpAddr,
    cancel: Arc<Notify>,
}

struct PreAuthRegistry {
    next_id: u64,
    entries: VecDeque<PreAuthEntry>,
}

/// Tracks connections that have not authenticated yet. When full, the oldest connection of the IP
/// holding the most slots gives way, so stalled clients never keep new ones out. There is no share
/// per IP: behind a reverse proxy every client has the same one.
struct PreAuthTracker {
    inner: StdMutex<PreAuthRegistry>,
}

struct PreAuthGuard {
    tracker: Arc<PreAuthTracker>,
    id: u64,
    cancel: Arc<Notify>,
}

impl PreAuthGuard {
    async fn cancelled(&self) {
        self.cancel.notified().await;
    }
}

impl Drop for PreAuthGuard {
    fn drop(&mut self) {
        let mut reg = self.tracker.inner.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(pos) = reg.entries.iter().position(|e| e.id == self.id) {
            reg.entries.remove(pos);
        }
    }
}

impl PreAuthTracker {
    fn new() -> Self {
        Self {
            inner: StdMutex::new(PreAuthRegistry {
                next_id: 1,
                entries: VecDeque::new(),
            }),
        }
    }

    fn register(self: &Arc<Self>, ip: std::net::IpAddr) -> PreAuthGuard {
        let mut reg = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if reg.entries.len() >= MAX_PRE_AUTH_CONNECTIONS {
            let mut counts: HashMap<std::net::IpAddr, usize> = HashMap::new();
            for entry in &reg.entries {
                *counts.entry(entry.ip).or_insert(0) += 1;
            }
            let worst = counts.into_iter().max_by_key(|(_, count)| *count);
            // Entries are in order of arrival, so the first match is the oldest.
            let oldest = worst.and_then(|(ip, _)| reg.entries.iter().position(|e| e.ip == ip));
            if let Some(old) = oldest.and_then(|pos| reg.entries.remove(pos)) {
                old.cancel.notify_one();
            }
        }
        let id = reg.next_id;
        reg.next_id = reg.next_id.wrapping_add(1);
        let cancel = Arc::new(Notify::new());
        reg.entries.push_back(PreAuthEntry {
            id,
            ip,
            cancel: Arc::clone(&cancel),
        });
        PreAuthGuard {
            tracker: Arc::clone(self),
            id,
            cancel,
        }
    }
}

#[derive(Clone)]
pub(crate) struct GatewayState {
    pub(crate) home: Option<PathBuf>,
    pub(crate) root: PathBuf,
    api_key: String,
    pub(crate) model_name: String,
    allowed_host: String,
    allowed_hosts: Vec<String>,
    cors_origins: Vec<String>,
    header_timeout: Duration,
    body_timeout: Duration,
    pub(crate) mcp_pool: Arc<McpPool>,
    runs: Arc<StdMutex<RunStore>>,
    pub(crate) sessions: Arc<StdMutex<SessionStore>>,
    responses: Arc<StdMutex<ResponseSessionStore>>,
    pre_auth: Arc<PreAuthTracker>,
    connections: Arc<Semaphore>,
    drains: Arc<Semaphore>,
    pub(crate) run_semaphore: Arc<Semaphore>,
    pub(crate) counter: Arc<AtomicU64>,
}

impl GatewayState {
    pub(crate) fn record_response_session(&self, response_id: String, session_id: String) {
        let mut store = self.responses.lock().unwrap_or_else(|p| p.into_inner());
        store.insert(response_id, session_id);
    }

    pub(crate) fn lookup_response_session(&self, response_id: &str) -> Option<String> {
        let store = self.responses.lock().unwrap_or_else(|p| p.into_inner());
        store.by_id.get(response_id).cloned()
    }
}

struct ResponseSessionStore {
    by_id: HashMap<String, String>,
    order: VecDeque<String>,
}

impl ResponseSessionStore {
    fn new() -> Self {
        Self {
            by_id: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn insert(&mut self, response_id: String, session_id: String) {
        if !self.by_id.contains_key(&response_id) {
            self.order.push_back(response_id.clone());
        }
        self.by_id.insert(response_id, session_id);
        while self.order.len() > MAX_RETAINED_RESPONSES {
            if let Some(evicted) = self.order.pop_front() {
                self.by_id.remove(&evicted);
            }
        }
    }
}

struct RunStore {
    by_id: HashMap<String, Arc<RunEntry>>,
    order: VecDeque<String>,
}

impl RunStore {
    fn new() -> Self {
        Self {
            by_id: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn active_count(&self) -> usize {
        self.by_id.values().filter(|e| !e.is_terminal()).count()
    }

    fn insert(&mut self, id: String, entry: Arc<RunEntry>) {
        self.by_id.insert(id.clone(), entry);
        self.order.push_back(id);
        while self.order.len() > MAX_RETAINED_RUNS {
            // H5: prefer evicting the oldest terminal run whose final result was already fetched
            // by a client; fall back to the oldest terminal run if none were fetched yet.
            let pos = self
                .order
                .iter()
                .position(|cand| {
                    self.by_id.get(cand).is_some_and(|e| {
                        e.is_terminal() && e.fetched_terminal.load(Ordering::Relaxed)
                    })
                })
                .or_else(|| {
                    self.order
                        .iter()
                        .position(|cand| self.by_id.get(cand).is_some_and(|e| e.is_terminal()))
                });
            let Some(pos) = pos else {
                break;
            };
            if let Some(evicted) = self.order.remove(pos) {
                self.by_id.remove(&evicted);
            }
        }
    }
}

pub(crate) struct SessionStore {
    by_id: HashMap<String, Arc<SessionEntry>>,
    /// `<profile>/cache/gateway_sessions`: one file per gateway session, naming its session in
    /// `state.db`, so a client that returns after an eviction or a restart finds its history.
    links: Option<PathBuf>,
    touch_seq: u64,
}

impl SessionStore {
    pub(crate) fn from_profile(home: Option<&Path>) -> Self {
        Self {
            by_id: HashMap::new(),
            links: home.map(|home| home.join("cache").join("gateway_sessions")),
            touch_seq: 0,
        }
    }

    pub(crate) fn get_or_create(&mut self, session_id: &str) -> Arc<SessionEntry> {
        self.touch_seq = self.touch_seq.wrapping_add(1);
        let now_seq = self.touch_seq;
        if let Some(existing) = self.by_id.get(session_id) {
            existing.last_used.store(now_seq, Ordering::Relaxed);
            return Arc::clone(existing);
        }
        while self.by_id.len() >= MAX_RETAINED_SESSIONS {
            // C3: only evict entries with strong_count == 1 (no spawned run task holding a clone
            // before acquiring `lock`) AND unlocked, preventing split-brain duplicate entries.
            let evict_key = self
                .by_id
                .iter()
                .filter(|(_, entry)| Arc::strong_count(entry) == 1 && entry.lock.try_lock().is_ok())
                .min_by_key(|(_, entry)| entry.last_used.load(Ordering::Relaxed))
                .map(|(k, _)| k.clone());
            let Some(key) = evict_key else {
                break;
            };
            self.by_id.remove(&key);
        }
        let restored_db_id = self
            .links
            .as_deref()
            .and_then(|links| read_session_link(links, session_id));
        let created = Arc::new(SessionEntry {
            lock: AsyncMutex::new(()),
            state: StdMutex::new(SessionTurnState {
                history: TurnHistory::default(),
                db_session_id: restored_db_id,
                caller_compaction: None,
            }),
            last_used: AtomicU64::new(now_seq),
        });
        self.by_id
            .insert(session_id.to_owned(), Arc::clone(&created));
        created
    }
}

/// Where the link of a client's session id lives. The id is the client's own text, of any length,
/// so the file is named by its digest.
fn session_link_path(links: &Path, session_id: &str) -> PathBuf {
    let digest = hermes_runtime::sha256_hex(session_id.as_bytes());
    links.join(format!("{digest}.json"))
}

fn read_session_link(links: &Path, session_id: &str) -> Option<String> {
    let text = std::fs::read_to_string(session_link_path(links, session_id)).ok()?;
    let (owner, db_id): (String, String) = serde_json::from_str(&text).ok()?;
    (owner == session_id && !db_id.is_empty()).then_some(db_id)
}

pub(crate) fn write_session_link(
    links: &Path,
    session_id: &str,
    db_id: &str,
) -> std::io::Result<()> {
    use std::io::Write;

    static NEXT: AtomicU64 = AtomicU64::new(0);
    if read_session_link(links, session_id).as_deref() == Some(db_id) {
        return Ok(());
    }
    std::fs::create_dir_all(links)?;
    let path = session_link_path(links, session_id);
    let text = serde_json::to_string(&(session_id, db_id))?;
    // A name of its own per write, so another gateway on this profile cannot share the file.
    let tmp = path.with_extension(format!(
        "json.{}.{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let written = options
        .open(&tmp)
        .and_then(|mut file| file.write_all(text.as_bytes()))
        // `rename` replaces the target on Windows too.
        .and_then(|()| std::fs::rename(&tmp, &path));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

pub(crate) struct SessionEntry {
    pub(crate) lock: AsyncMutex<()>,
    pub(crate) state: StdMutex<SessionTurnState>,
    last_used: AtomicU64,
}

#[derive(Default)]
pub(crate) struct SessionTurnState {
    pub(crate) history: TurnHistory,
    pub(crate) db_session_id: Option<String>,
    pub(crate) caller_compaction: Option<CallerCompaction>,
}

struct PendingClarify {
    prompt_id: String,
    generation: u64,
    tx: oneshot::Sender<String>,
}

struct PendingApproval {
    approval_id: String,
    tx: oneshot::Sender<ApprovalDecision>,
}

struct RunInner {
    status: &'static str,
    output: Option<String>,
    input_tokens: u64,
    output_tokens: u64,
    /// Events with their sequence numbers. Text deltas are dropped first when the buffer is full,
    /// so numbers of the kept events may have gaps.
    events: VecDeque<(usize, Value)>,
    next_seq: usize,
    /// Answer text not yet sent as a `message.delta` event.
    pending_delta: String,
    delta_sent: Option<std::time::Instant>,
    pending_clarify: Option<PendingClarify>,
    clarify_generation: u64,
    pending_approval: Option<PendingApproval>,
    approval_generation: u64,
}

impl RunInner {
    fn push_bounded_event(&mut self, event: Value) {
        self.events.push_back((self.next_seq, event));
        self.next_seq += 1;
        while self.events.len() > MAX_EVENTS_PER_RUN {
            // A late reader still gets the whole answer from the final event, but not a lost tool
            // event, so the oldest text goes first.
            let oldest_delta = self
                .events
                .iter()
                .position(|(_, event)| event["event"] == MESSAGE_DELTA);
            self.events.remove(oldest_delta.unwrap_or(0));
        }
    }

    /// Queue the held text as one event, so it keeps its place before whatever follows.
    fn flush_delta(&mut self, run_id: &str) {
        if self.pending_delta.is_empty() {
            return;
        }
        let delta = std::mem::take(&mut self.pending_delta);
        self.delta_sent = Some(std::time::Instant::now());
        self.push_bounded_event(json!({
            "event": MESSAGE_DELTA,
            "run_id": run_id,
            "delta": delta,
        }));
    }
}

struct RunEntry {
    run_id: String,
    session_id: String,
    interactive_approvals: bool,
    cancel: Arc<AtomicBool>,
    fetched_terminal: AtomicBool,
    notify: Notify,
    inner: StdMutex<RunInner>,
}

impl RunEntry {
    fn new(run_id: String, session_id: String, interactive_approvals: bool) -> Self {
        Self {
            run_id,
            session_id,
            interactive_approvals,
            cancel: Arc::new(AtomicBool::new(false)),
            fetched_terminal: AtomicBool::new(false),
            notify: Notify::new(),
            inner: StdMutex::new(RunInner {
                status: "queued",
                output: None,
                input_tokens: 0,
                output_tokens: 0,
                events: VecDeque::new(),
                next_seq: 0,
                pending_delta: String::new(),
                delta_sent: None,
                pending_clarify: None,
                clarify_generation: 0,
                pending_approval: None,
                approval_generation: 0,
            }),
        }
    }

    fn is_terminal(&self) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        is_terminal_status(guard.status)
    }

    fn mark_terminal_fetched(&self) {
        if self.is_terminal() {
            self.fetched_terminal.store(true, Ordering::Relaxed);
        }
    }

    fn push_event(&self, event: Value) {
        {
            let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            guard.flush_delta(&self.run_id);
            guard.push_bounded_event(event);
        }
        self.notify.notify_waiters();
    }

    /// What the model thought before its text or its tool call, as one event.
    fn push_thought(&self, thought: &mut String) {
        let text = std::mem::take(thought);
        if !text.trim().is_empty() {
            self.push_event(json!({
                "event": "reasoning.available",
                "run_id": self.run_id,
                "text": text,
            }));
        }
    }

    /// Stream answer text. Tokens that come faster than `DELTA_INTERVAL` share one event.
    fn push_delta(&self, text: &str) {
        {
            let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            guard.pending_delta.push_str(text);
            if guard
                .delta_sent
                .is_some_and(|sent| sent.elapsed() < DELTA_INTERVAL)
            {
                return;
            }
            guard.flush_delta(&self.run_id);
        }
        self.notify.notify_waiters();
    }

    fn set_status(&self, status: &'static str) {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if !is_terminal_status(guard.status) && guard.status != "stopping" {
            guard.status = status;
        }
        drop(guard);
        self.notify.notify_waiters();
    }

    fn finish(
        &self,
        status: &'static str,
        output: Option<String>,
        input_tokens: u64,
        output_tokens: u64,
        terminal_event: Value,
    ) {
        let settled_prompt = {
            let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            if is_terminal_status(guard.status) {
                return;
            }
            guard.flush_delta(&self.run_id);
            let settled = guard.pending_clarify.take().map(|p| p.prompt_id);
            if let Some(ref pid) = settled {
                guard.push_bounded_event(json!({
                    "event": "clarify.settled",
                    "run_id": self.run_id,
                    "prompt_id": pid,
                }));
            }
            if let Some(pending) = guard.pending_approval.take() {
                guard.push_bounded_event(json!({
                    "event": "approval.settled",
                    "run_id": self.run_id,
                    "approval_id": pending.approval_id,
                    "decision": "deny",
                }));
                drop(pending.tx);
            }
            guard.status = status;
            guard.output = output;
            guard.input_tokens = input_tokens;
            guard.output_tokens = output_tokens;
            guard.push_bounded_event(terminal_event);
            settled
        };
        let _ = settled_prompt;
        self.notify.notify_waiters();
    }

    fn snapshot_status(&self) -> Value {
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        json!({
            "run_id": self.run_id,
            "session_id": self.session_id,
            "status": guard.status,
            "output": guard.output,
            "usage": {
                "input_tokens": guard.input_tokens,
                "output_tokens": guard.output_tokens,
            }
        })
    }

    fn request_stop(&self) -> &'static str {
        self.cancel.store(true, Ordering::SeqCst);
        let status = {
            let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(pending) = guard.pending_clarify.take() {
                guard.push_bounded_event(json!({
                    "event": "clarify.settled",
                    "run_id": self.run_id,
                    "prompt_id": pending.prompt_id,
                }));
                drop(pending.tx);
            }
            if let Some(pending) = guard.pending_approval.take() {
                guard.push_bounded_event(json!({
                    "event": "approval.settled",
                    "run_id": self.run_id,
                    "approval_id": pending.approval_id,
                    "decision": "deny",
                }));
                drop(pending.tx);
            }
            if !is_terminal_status(guard.status) {
                guard.status = "stopping";
            }
            guard.status
        };
        self.notify.notify_waiters();
        status
    }

    fn submit_clarify(&self, request_id: &str, generation: u64, answer: String) -> bool {
        let tx = {
            let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            let matches = guard
                .pending_clarify
                .as_ref()
                .is_some_and(|p| p.prompt_id == request_id && p.generation == generation);
            if !matches {
                return false;
            }
            let pending = guard.pending_clarify.take().unwrap();
            guard.push_bounded_event(json!({
                "event": "clarify.settled",
                "run_id": self.run_id,
                "prompt_id": pending.prompt_id,
            }));
            if guard.status == "waiting_for_approval" {
                guard.status = "running";
            }
            pending.tx
        };
        self.notify.notify_waiters();
        tx.send(answer).is_ok()
    }

    fn submit_approval(
        &self,
        approval_id: Option<&str>,
        decision_label: &str,
        decision: ApprovalDecision,
    ) -> bool {
        let tx = {
            let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            let matches = guard
                .pending_approval
                .as_ref()
                .is_some_and(|p| approval_id.is_none_or(|id| p.approval_id == id));
            if !matches {
                return false;
            }
            let pending = guard.pending_approval.take().unwrap();
            guard.push_bounded_event(json!({
                "event": "approval.settled",
                "run_id": self.run_id,
                "approval_id": pending.approval_id,
                "decision": decision_label,
            }));
            if guard.status == "waiting_for_approval" {
                guard.status = "running";
            }
            pending.tx
        };
        self.notify.notify_waiters();
        tx.send(decision).is_ok()
    }
}

struct RunFinishGuard {
    entry: Arc<RunEntry>,
    finished: bool,
}

impl RunFinishGuard {
    fn new(entry: Arc<RunEntry>) -> Self {
        Self {
            entry,
            finished: false,
        }
    }

    fn mark_finished(&mut self) {
        self.finished = true;
    }
}

impl Drop for RunFinishGuard {
    fn drop(&mut self) {
        if !self.finished && !self.entry.is_terminal() {
            let msg = "internal error: run terminated unexpectedly";
            self.entry.finish(
                "failed",
                Some(msg.to_owned()),
                0,
                0,
                json!({
                    "event": "run.failed",
                    "run_id": self.entry.run_id,
                    "status": "failed",
                    "error": msg,
                }),
            );
        }
    }
}

fn is_terminal_status(status: &str) -> bool {
    matches!(status, "completed" | "failed" | "cancelled" | "interrupted")
}

fn is_terminal_event_name(name: Option<&str>) -> bool {
    matches!(
        name,
        Some("run.completed" | "run.failed" | "run.cancelled" | "run.interrupted")
    )
}

pub async fn run(home: Option<&Path>, command: Command) -> Result<u8, String> {
    match command {
        Command::Run(args) => serve(home, args).await.map(|()| 0),
    }
}

fn validate_api_key(raw: Option<&str>) -> Result<String, String> {
    let Some(key) = raw else {
        return Err(format!(
            "gateway API server requires an API key of at least {MIN_API_KEY_LEN} characters \
             (set platforms.api_server.extra.key in config.yaml or API_SERVER_KEY)"
        ));
    };
    let trimmed = key.trim();
    if trimmed.len() < MIN_API_KEY_LEN {
        return Err(format!(
            "gateway API key must be at least {MIN_API_KEY_LEN} characters (got {})",
            trimmed.len()
        ));
    }
    // H1: reject obvious placeholder values and low-entropy repeated-character keys.
    let lower = trimmed.to_ascii_lowercase();
    const WEAK_MARKERS: &[&str] = &[
        "your_api_key",
        "your-api-key",
        "changeme",
        "change_me",
        "change-me",
        "replace_me",
        "replace-me",
        "placeholder",
        "example_api_key",
        "example-api-key",
        "example_key",
        "example-key",
        "insert_key",
        "put_your_key",
        "secret_key_here",
    ];
    if WEAK_MARKERS.iter().any(|m| lower.contains(m)) {
        return Err(
            "gateway API key appears to be a placeholder; configure a strong random secret"
                .to_owned(),
        );
    }
    let distinct: std::collections::HashSet<char> = trimmed.chars().collect();
    if distinct.len() < 4 {
        return Err(
            "gateway API key has too little entropy (fewer than 4 distinct characters); configure a strong random secret"
                .to_owned(),
        );
    }
    Ok(trimmed.to_owned())
}

pub async fn serve(home: Option<&Path>, args: RunArgs) -> Result<(), String> {
    if let Some(home) = home {
        hermes_runtime::storage::recover_unfinished_turns(home);
    }
    let settings = load_chat_settings(home)?;
    let api: ApiServerSettings = settings.api_server.clone();
    let tg = settings.telegram.clone();
    let dc = settings.discord.clone();
    let sl = settings.slack.clone();
    let stt = settings.stt.clone();
    let only = args
        .only
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    if let Some(ref mode) = only {
        if !matches!(mode.as_str(), "api" | "telegram" | "discord" | "slack") {
            return Err(format!(
                "invalid --only value '{mode}' (expected 'api', 'telegram', 'discord', or 'slack')"
            ));
        }
    }

    let tg_available = tg.enabled && tg.bot_token.is_some() && tg.enabled_explicit != Some(false);
    let dc_available = dc.enabled && dc.bot_token.is_some() && dc.enabled_explicit != Some(false);
    let sl_available = sl.enabled
        && sl.bot_token.is_some()
        && sl.app_token.is_some()
        && sl.enabled_explicit != Some(false);
    let api_cli_requested = args.host.is_some() || args.port.is_some() || args.key.is_some();
    let api_configured = api.enabled || api.key.is_some() || api_cli_requested;

    let want_telegram = match only.as_deref() {
        Some("telegram") => true,
        Some(_) => false,
        None => tg_available,
    };
    let want_discord = match only.as_deref() {
        Some("discord") => true,
        Some(_) => false,
        None => dc_available,
    };
    let want_slack = match only.as_deref() {
        Some("slack") => true,
        Some(_) => false,
        None => sl_available,
    };
    let any_messaging = want_telegram || want_discord || want_slack;
    let want_api = match only.as_deref() {
        Some("api") => true,
        Some(_) => false,
        None => {
            if api.enabled_explicit == Some(false) {
                if any_messaging && !api_cli_requested {
                    false
                } else {
                    return Err(
                        "platforms.api_server.enabled is false in config.yaml; enable it before running `hsr gateway run`"
                            .to_owned(),
                    );
                }
            } else {
                api_configured || !any_messaging
            }
        }
    };

    if want_api && api.enabled_explicit == Some(false) {
        return Err(
            "platforms.api_server.enabled is false in config.yaml; enable it before running `hsr gateway run`"
                .to_owned(),
        );
    }
    if want_telegram && tg.enabled_explicit == Some(false) {
        return Err(
            "platforms.telegram.enabled is false in config.yaml; enable it before running `hsr gateway run`"
                .to_owned(),
        );
    }
    if want_telegram && tg.bot_token.is_none() {
        return Err(
            "Telegram gateway requires TELEGRAM_BOT_TOKEN (or platforms.telegram.token in config.yaml)"
                .to_owned(),
        );
    }
    if want_discord && dc.enabled_explicit == Some(false) {
        return Err(
            "platforms.discord.enabled is false in config.yaml; enable it before running `hsr gateway run`"
                .to_owned(),
        );
    }
    if want_discord && dc.bot_token.is_none() {
        return Err(
            "Discord gateway requires DISCORD_BOT_TOKEN (or platforms.discord.token in config.yaml)"
                .to_owned(),
        );
    }
    if want_slack && sl.enabled_explicit == Some(false) {
        return Err(
            "platforms.slack.enabled is false in config.yaml; enable it before running `hsr gateway run`"
                .to_owned(),
        );
    }
    if want_slack && (sl.bot_token.is_none() || sl.app_token.is_none()) {
        return Err(
            "Slack gateway requires SLACK_BOT_TOKEN and SLACK_APP_TOKEN (Socket Mode)".to_owned(),
        );
    }

    let root = std::env::current_dir().map_err(|e| format!("failed reading cwd: {e}"))?;

    // Warm MCP servers in the background so `/health` and messaging bots answer promptly.
    let mcp_pool = Arc::new(McpPool::new());
    if !settings.mcp_servers.is_empty() {
        let pool = Arc::clone(&mcp_pool);
        let servers = settings.mcp_servers.clone();
        let home_owned = home.map(Path::to_path_buf);
        let limit = settings.mcp_result_size_chars;
        tokio::spawn(async move {
            let (_, warnings) = pool.acquire(&servers, home_owned, limit).await;
            for warning in warnings {
                eprintln!("MCP startup warning: {warning}");
            }
        });
    }

    let shutdown = Arc::new(Notify::new());

    if !want_api && any_messaging {
        let sig_shutdown = Arc::clone(&shutdown);
        tokio::spawn(wait_for_shutdown_signal(sig_shutdown));
        let mut handles = Vec::new();
        if want_telegram {
            let h = home.map(Path::to_path_buf);
            let r = root.clone();
            let p = Arc::clone(&mcp_pool);
            let s = Arc::clone(&shutdown);
            handles.push(tokio::spawn(async move {
                crate::gateway_telegram::serve_telegram(h, r, tg, stt, p, s).await
            }));
        }
        if want_discord {
            let h = home.map(Path::to_path_buf);
            let r = root.clone();
            let p = Arc::clone(&mcp_pool);
            let s = Arc::clone(&shutdown);
            handles.push(tokio::spawn(async move {
                crate::gateway_discord::serve_discord(h, r, dc, p, s).await
            }));
        }
        if want_slack {
            let h = home.map(Path::to_path_buf);
            let r = root.clone();
            let p = Arc::clone(&mcp_pool);
            let s = Arc::clone(&shutdown);
            handles.push(tokio::spawn(async move {
                crate::gateway_slack::serve_slack(h, r, sl, p, s).await
            }));
        }
        let mut first_err: Option<String> = None;
        for h in handles {
            match h.await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
                Err(e) => {
                    if first_err.is_none() {
                        first_err = Some(e.to_string());
                    }
                }
            }
        }
        mcp_pool.shutdown().await;
        return match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        };
    }

    let host = args.host.unwrap_or(api.host);
    let port = args.port.unwrap_or(api.port);
    let api_key = match args.key {
        Some(cli_key) => {
            if cli_key.trim().is_empty() {
                return Err(format!(
                    "gateway --key must not be empty (require at least {MIN_API_KEY_LEN} characters)"
                ));
            }
            eprintln!(
                "Warning: passing --key on the command line may expose it in process listings; prefer API_SERVER_KEY or platforms.api_server.extra.key"
            );
            validate_api_key(Some(&cli_key))?
        }
        None => validate_api_key(api.key.as_deref())?,
    };

    let addr = format!("{host}:{port}");
    let listener = TcpListener::bind(&addr)
        .await
        .map_err(|e| format!("failed binding gateway API server on {addr}: {e}"))?;
    let bound = listener.local_addr().map(|a| a.to_string()).unwrap_or(addr);
    eprintln!("Hermes gateway API server & dashboard listening on http://{bound}");

    let mut bg_handles = Vec::new();
    if want_telegram {
        let tg_home = home.map(Path::to_path_buf);
        let tg_root = root.clone();
        let tg_pool = Arc::clone(&mcp_pool);
        let tg_shutdown = Arc::clone(&shutdown);
        bg_handles.push(tokio::spawn(async move {
            if let Err(err) = crate::gateway_telegram::serve_telegram(
                tg_home,
                tg_root,
                tg,
                stt,
                tg_pool,
                tg_shutdown,
            )
            .await
            {
                eprintln!("Telegram gateway stopped with error: {err}");
            }
        }));
    }
    if want_discord {
        let dc_home = home.map(Path::to_path_buf);
        let dc_root = root.clone();
        let dc_pool = Arc::clone(&mcp_pool);
        let dc_shutdown = Arc::clone(&shutdown);
        bg_handles.push(tokio::spawn(async move {
            if let Err(err) =
                crate::gateway_discord::serve_discord(dc_home, dc_root, dc, dc_pool, dc_shutdown)
                    .await
            {
                eprintln!("Discord gateway stopped with error: {err}");
            }
        }));
    }
    if want_slack {
        let sl_home = home.map(Path::to_path_buf);
        let sl_root = root.clone();
        let sl_pool = Arc::clone(&mcp_pool);
        let sl_shutdown = Arc::clone(&shutdown);
        bg_handles.push(tokio::spawn(async move {
            if let Err(err) =
                crate::gateway_slack::serve_slack(sl_home, sl_root, sl, sl_pool, sl_shutdown).await
            {
                eprintln!("Slack gateway stopped with error: {err}");
            }
        }));
    }

    let outcome = serve_on_listener_full(
        listener,
        home.map(Path::to_path_buf),
        root,
        api_key,
        api.model_name,
        host,
        api.allowed_hosts,
        api.cors_origins,
        Arc::clone(&mcp_pool),
        Duration::from_secs(HTTP_HEADER_TIMEOUT_SECS),
        Duration::from_secs(HTTP_BODY_TIMEOUT_SECS),
        Arc::clone(&shutdown),
    )
    .await;

    shutdown.notify_waiters();
    for handle in bg_handles {
        let _ = handle.await;
    }
    outcome
}

async fn wait_for_shutdown_signal(shutdown: Arc<Notify>) {
    #[cfg(unix)]
    {
        if let Ok(mut terminate) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = terminate.recv() => {}
            }
        } else {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
    shutdown.notify_waiters();
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn serve_on_listener_with_options(
    listener: TcpListener,
    home: Option<PathBuf>,
    root: PathBuf,
    api_key: String,
    allowed_host: String,
    allowed_hosts: Vec<String>,
    cors_origins: Vec<String>,
    mcp_pool: Arc<McpPool>,
    header_timeout: Duration,
    body_timeout: Duration,
) -> Result<(), String> {
    serve_on_listener_full(
        listener,
        home,
        root,
        api_key,
        "hermes-agent".to_owned(),
        allowed_host,
        allowed_hosts,
        cors_origins,
        mcp_pool,
        header_timeout,
        body_timeout,
        Arc::new(Notify::new()),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn serve_on_listener_full(
    listener: TcpListener,
    home: Option<PathBuf>,
    root: PathBuf,
    api_key: String,
    model_name: String,
    allowed_host: String,
    allowed_hosts: Vec<String>,
    cors_origins: Vec<String>,
    mcp_pool: Arc<McpPool>,
    header_timeout: Duration,
    body_timeout: Duration,
    shutdown: Arc<Notify>,
) -> Result<(), String> {
    let api_key = validate_api_key(Some(&api_key))?;
    let sessions = SessionStore::from_profile(home.as_deref());
    let state = GatewayState {
        home,
        root,
        api_key,
        model_name,
        allowed_host,
        allowed_hosts,
        cors_origins,
        header_timeout,
        body_timeout,
        mcp_pool: Arc::clone(&mcp_pool),
        runs: Arc::new(StdMutex::new(RunStore::new())),
        sessions: Arc::new(StdMutex::new(sessions)),
        responses: Arc::new(StdMutex::new(ResponseSessionStore::new())),
        pre_auth: Arc::new(PreAuthTracker::new()),
        connections: Arc::new(Semaphore::new(MAX_CONCURRENT_CONNECTIONS)),
        drains: Arc::new(Semaphore::new(MAX_EARLY_DRAINS)),
        run_semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_RUNS)),
        counter: Arc::new(AtomicU64::new(1)),
    };

    #[cfg(unix)]
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(|e| e.to_string())?;
    let interrupt = tokio::signal::ctrl_c();
    tokio::pin!(interrupt);

    #[cfg(unix)]
    let outcome = loop {
        tokio::select! {
            res = &mut interrupt => break res.map_err(|e| e.to_string()),
            _ = terminate.recv() => break Ok(()),
            _ = shutdown.notified() => break Ok(()),
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, peer_addr)) => {
                        let state = state.clone();
                        tokio::spawn(async move {
                            let _ = handle_http_connection(stream, peer_addr.ip(), state).await;
                        });
                    }
                    Err(err) => {
                        eprintln!("gateway accept error: {err}");
                        tokio::time::sleep(Duration::from_millis(ACCEPT_ERROR_BACKOFF_MS)).await;
                    }
                }
            }
        }
    };

    #[cfg(not(unix))]
    let outcome = loop {
        tokio::select! {
            res = &mut interrupt => break res.map_err(|e| e.to_string()),
            _ = shutdown.notified() => break Ok(()),
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, peer_addr)) => {
                        let state = state.clone();
                        tokio::spawn(async move {
                            let _ = handle_http_connection(stream, peer_addr.ip(), state).await;
                        });
                    }
                    Err(err) => {
                        eprintln!("gateway accept error: {err}");
                        tokio::time::sleep(Duration::from_millis(ACCEPT_ERROR_BACKOFF_MS)).await;
                    }
                }
            }
        }
    };

    // Gracefully drain active runs (up to GATEWAY_DRAIN_TIMEOUT_SECS) before cancelling remaining runs.
    let active_count = state
        .runs
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .active_count();
    if active_count > 0 {
        eprintln!(
            "Gateway shutting down: draining {active_count} active run(s) (up to {GATEWAY_DRAIN_TIMEOUT_SECS}s; Ctrl-C again to force stop)..."
        );
        let deadline =
            tokio::time::Instant::now() + Duration::from_secs(GATEWAY_DRAIN_TIMEOUT_SECS);
        let force_interrupt = tokio::signal::ctrl_c();
        tokio::pin!(force_interrupt);
        loop {
            let remaining = state
                .runs
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .active_count();
            if remaining == 0 || tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::select! {
                _ = &mut force_interrupt => break,
                _ = tokio::time::sleep(Duration::from_millis(200)) => {}
            }
        }
    }
    let active_runs: Vec<Arc<RunEntry>> = state
        .runs
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .by_id
        .values()
        .cloned()
        .collect();
    for run in active_runs {
        if !run.is_terminal() {
            run.request_stop();
        }
    }
    hermes_runtime::mcp::flush_cancellations().await;
    mcp_pool.shutdown().await;
    outcome
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

struct ReadHttpError {
    status: u16,
    reason: &'static str,
    message: &'static str,
}

impl ReadHttpError {
    const fn new(status: u16, reason: &'static str, message: &'static str) -> Self {
        Self {
            status,
            reason,
            message,
        }
    }
}

/// Read at most `max_bytes` up to and including `\n` without allocating unbounded memory on
/// adversarial inputs lacking line breaks (C1).
async fn read_bounded_line(
    stream: &mut BufReader<TcpStream>,
    max_bytes: usize,
    oversize: ReadHttpError,
) -> Result<Option<String>, ReadHttpError> {
    let mut buf = Vec::new();
    let limit = max_bytes.saturating_add(1) as u64;
    let n = stream
        .take(limit)
        .read_until(b'\n', &mut buf)
        .await
        .map_err(|_| ReadHttpError::new(400, "Bad Request", "read error"))?;
    if n == 0 {
        return Ok(None);
    }
    if buf.len() > max_bytes || (!buf.ends_with(b"\n") && buf.len() >= max_bytes) {
        return Err(oversize);
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|_| ReadHttpError::new(400, "Bad Request", "invalid UTF-8 in HTTP head"))
}

/// Headers are collected into `headers` as they arrive, so that an answer to a head that never
/// completed can still carry CORS headers for its `Origin`.
async fn read_http_head(
    stream: &mut BufReader<TcpStream>,
    headers: &mut HashMap<String, String>,
) -> Result<Option<(String, String)>, ReadHttpError> {
    let Some(request_line) = read_bounded_line(
        stream,
        MAX_REQUEST_LINE_BYTES,
        ReadHttpError::new(431, "Request Header Fields Too Large", "headers too large"),
    )
    .await?
    else {
        return Ok(None);
    };
    let trimmed = request_line.trim_end_matches(['\r', '\n']);
    let mut parts = trimmed.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| ReadHttpError::new(400, "Bad Request", "bad request line"))?
        .to_owned();
    let raw_target = parts
        .next()
        .ok_or_else(|| ReadHttpError::new(400, "Bad Request", "bad request line"))?;
    let path = raw_target
        .split('?')
        .next()
        .unwrap_or(raw_target)
        .to_owned();

    let mut header_bytes = request_line.len();
    loop {
        let remaining = MAX_HTTP_HEADER_BYTES.saturating_sub(header_bytes);
        if remaining == 0 {
            return Err(ReadHttpError::new(
                431,
                "Request Header Fields Too Large",
                "headers too large",
            ));
        }
        let Some(line) = read_bounded_line(
            stream,
            remaining,
            ReadHttpError::new(431, "Request Header Fields Too Large", "headers too large"),
        )
        .await?
        else {
            return Err(ReadHttpError::new(
                400,
                "Bad Request",
                "unexpected eof in headers",
            ));
        };
        header_bytes = header_bytes.saturating_add(line.len());
        if header_bytes > MAX_HTTP_HEADER_BYTES {
            return Err(ReadHttpError::new(
                431,
                "Request Header Fields Too Large",
                "headers too large",
            ));
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    Ok(Some((method, path)))
}

/// Stream exactly `remaining` bytes into `body` in bounded 8 KiB chunks so an untrusted
/// `Content-Length` or chunk size header can never trigger an upfront multi-megabyte allocation
/// before the bytes actually arrive over the socket (C2).
async fn read_exact_streaming(
    stream: &mut BufReader<TcpStream>,
    body: &mut Vec<u8>,
    mut remaining: usize,
) -> Result<(), ReadHttpError> {
    let mut buf = [0u8; 8192];
    while remaining > 0 {
        let to_read = remaining.min(buf.len());
        let n = stream
            .read(&mut buf[..to_read])
            .await
            .map_err(|_| ReadHttpError::new(400, "Bad Request", "read error"))?;
        if n == 0 {
            return Err(ReadHttpError::new(
                400,
                "Bad Request",
                "unexpected eof in body",
            ));
        }
        if body.len().saturating_add(n) > MAX_HTTP_BODY_BYTES {
            return Err(ReadHttpError::new(
                413,
                "Payload Too Large",
                "body too large",
            ));
        }
        body.extend_from_slice(&buf[..n]);
        remaining -= n;
    }
    Ok(())
}

async fn read_http_body(
    stream: &mut BufReader<TcpStream>,
    headers: &HashMap<String, String>,
) -> Result<Vec<u8>, ReadHttpError> {
    let mut body = Vec::new();
    if headers
        .get("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"))
    {
        loop {
            let Some(size_line) = read_bounded_line(
                stream,
                MAX_CHUNK_LINE_BYTES,
                ReadHttpError::new(400, "Bad Request", "bad chunk size"),
            )
            .await?
            else {
                return Err(ReadHttpError::new(
                    400,
                    "Bad Request",
                    "unexpected eof in chunked body",
                ));
            };
            let size_hex = size_line.trim().split(';').next().unwrap_or("");
            let chunk_len = usize::from_str_radix(size_hex, 16)
                .map_err(|_| ReadHttpError::new(400, "Bad Request", "bad chunk size"))?;
            if chunk_len == 0 {
                // Consume bounded trailer lines until empty line.
                let mut trailer_bytes = 0usize;
                for _ in 0..MAX_TRAILER_LINES {
                    let rem = MAX_TRAILER_BYTES.saturating_sub(trailer_bytes);
                    if rem == 0 {
                        return Err(ReadHttpError::new(
                            431,
                            "Request Header Fields Too Large",
                            "trailers too large",
                        ));
                    }
                    let Some(trailer) = read_bounded_line(
                        stream,
                        rem,
                        ReadHttpError::new(
                            431,
                            "Request Header Fields Too Large",
                            "trailers too large",
                        ),
                    )
                    .await?
                    else {
                        break;
                    };
                    trailer_bytes = trailer_bytes.saturating_add(trailer.len());
                    if trailer.trim_end_matches(['\r', '\n']).is_empty() {
                        break;
                    }
                }
                break;
            }
            if body.len().saturating_add(chunk_len) > MAX_HTTP_BODY_BYTES {
                return Err(ReadHttpError::new(
                    413,
                    "Payload Too Large",
                    "body too large",
                ));
            }
            read_exact_streaming(stream, &mut body, chunk_len).await?;
            let mut crlf = [0u8; 2];
            stream
                .read_exact(&mut crlf)
                .await
                .map_err(|_| ReadHttpError::new(400, "Bad Request", "read error"))?;
        }
    } else if let Some(cl) = headers.get("content-length") {
        let len = cl
            .parse::<usize>()
            .map_err(|_| ReadHttpError::new(400, "Bad Request", "bad content-length"))?;
        if len > MAX_HTTP_BODY_BYTES {
            return Err(ReadHttpError::new(
                413,
                "Payload Too Large",
                "body too large",
            ));
        }
        if len > 0 {
            read_exact_streaming(stream, &mut body, len).await?;
        }
    }
    Ok(body)
}

#[cfg(test)]
struct HttpRequest {
    #[allow(dead_code)]
    method: String,
    #[allow(dead_code)]
    path: String,
    #[allow(dead_code)]
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

#[cfg(test)]
async fn read_http_request(
    stream: &mut BufReader<TcpStream>,
    header_timeout: Duration,
    body_timeout: Duration,
) -> Result<Option<HttpRequest>, ReadHttpError> {
    let mut headers = HashMap::new();
    let head = tokio::time::timeout(header_timeout, read_http_head(stream, &mut headers))
        .await
        .map_err(|_| ReadHttpError::new(408, "Request Timeout", "header read timed out"))??;
    let Some((method, path)) = head else {
        return Ok(None);
    };
    let body = tokio::time::timeout(body_timeout, read_http_body(stream, &headers))
        .await
        .map_err(|_| ReadHttpError::new(408, "Request Timeout", "body read timed out"))??;
    Ok(Some(HttpRequest {
        method,
        path,
        headers,
        body,
    }))
}

pub(crate) async fn write_all_timeout(stream: &mut TcpStream, bytes: &[u8]) -> std::io::Result<()> {
    tokio::time::timeout(
        Duration::from_secs(HTTP_WRITE_TIMEOUT_SECS),
        stream.write_all(bytes),
    )
    .await
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "http write timed out"))?
}

pub(crate) async fn flush_timeout(stream: &mut TcpStream) -> std::io::Result<()> {
    tokio::time::timeout(Duration::from_secs(HTTP_WRITE_TIMEOUT_SECS), stream.flush())
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "http flush timed out"))?
}

#[cfg(test)]
async fn write_json(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    payload: &Value,
) -> std::io::Result<()> {
    write_json_cors(stream, status, reason, payload, None).await
}

pub(crate) async fn write_json_cors(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    payload: &Value,
    cors_origin: Option<&str>,
) -> std::io::Result<()> {
    let body = serde_json::to_vec(payload).unwrap_or_else(|_| b"{}".to_vec());
    let cors_headers = match cors_origin {
        Some(origin) => format!("Access-Control-Allow-Origin: {origin}\r\nVary: Origin\r\n"),
        None => String::new(),
    };
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\n{cors_headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    write_all_timeout(stream, header.as_bytes()).await?;
    write_all_timeout(stream, &body).await?;
    flush_timeout(stream).await
}

/// Half-close the write half (FIN) and briefly drain a bounded slice of unread client body bytes
/// so closing the socket after an early 401/415/403/413 response does not emit a TCP RST that
/// wipes the response before the client reads it (C2 / RFC 7230 §6.6).
async fn drain_unread_request(stream: &mut TcpStream) {
    let _ = tokio::time::timeout(
        Duration::from_millis(EARLY_DRAIN_TIMEOUT_MS),
        stream.shutdown(),
    )
    .await;
    let mut drain_buf = [0u8; 4096];
    let mut drained = 0usize;
    let deadline = tokio::time::Instant::now() + Duration::from_millis(EARLY_DRAIN_TIMEOUT_MS);
    while drained < EARLY_DRAIN_MAX_BYTES {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, stream.read(&mut drain_buf)).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
            Ok(Ok(n)) => drained += n,
        }
    }
}

/// Answer before the request was read in full, then drain it in a task of its own, so that the
/// caller's connection and pre-auth slots are free at once. With no drain slot left the socket is
/// closed right away, and the client may see a reset instead of the answer.
async fn write_early_json_cors(
    mut stream: TcpStream,
    status: u16,
    reason: &str,
    payload: &Value,
    cors_origin: Option<&str>,
    drains: &Arc<Semaphore>,
) -> std::io::Result<()> {
    write_json_cors(&mut stream, status, reason, payload, cors_origin).await?;
    if let Ok(permit) = Arc::clone(drains).try_acquire_owned() {
        tokio::spawn(async move {
            drain_unread_request(&mut stream).await;
            drop(permit);
        });
    }
    Ok(())
}

async fn write_cors_preflight(
    stream: &mut TcpStream,
    cors_origin: Option<&str>,
) -> std::io::Result<()> {
    let cors_headers = match cors_origin {
        Some(origin) => format!(
            "Access-Control-Allow-Origin: {origin}\r\n\
             Access-Control-Allow-Methods: GET, POST, OPTIONS\r\n\
             Access-Control-Allow-Headers: Authorization, Content-Type, X-Hermes-Session-Key\r\n\
             Access-Control-Max-Age: 600\r\n\
             Vary: Origin\r\n"
        ),
        None => String::new(),
    };
    let resp = format!(
        "HTTP/1.1 204 No Content\r\n{cors_headers}Content-Length: 0\r\nConnection: close\r\n\r\n"
    );
    write_all_timeout(stream, resp.as_bytes()).await?;
    flush_timeout(stream).await
}

fn check_auth(headers: &HashMap<String, String>, expected_key: &str) -> bool {
    let expected = expected_key.trim();
    if expected.len() < MIN_API_KEY_LEN {
        return false;
    }
    let Some(auth) = headers.get("authorization") else {
        return false;
    };
    let Some(token) = auth
        .strip_prefix("Bearer ")
        .or_else(|| auth.strip_prefix("bearer "))
    else {
        return false;
    };
    constant_time_eq(token.trim().as_bytes(), expected.as_bytes())
}

/// Validate browser `Origin` header against `cors_origins`, returning the origin string to echo
/// in `Access-Control-Allow-Origin` (C6), `Ok(None)` when no `Origin` header was sent, or `Err(())`
/// when the origin is disallowed.
fn resolve_cors_origin(
    headers: &HashMap<String, String>,
    allowed_origins: &[String],
) -> Result<Option<String>, ()> {
    let Some(origin) = headers.get("origin").map(|s| s.trim()) else {
        return Ok(None);
    };
    if origin.is_empty()
        || origin
            .bytes()
            .any(|b| b == b'\r' || b == b'\n' || b.is_ascii_control())
    {
        return Err(());
    }
    if allowed_origins
        .iter()
        .any(|allowed| allowed == "*" || allowed.eq_ignore_ascii_case(origin))
    {
        Ok(Some(origin.to_owned()))
    } else {
        Err(())
    }
}

fn extract_host_name(raw_host: &str) -> Option<String> {
    let trimmed = raw_host.trim();
    if trimmed.is_empty()
        || trimmed
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control() || b == b'/' || b == b'@')
    {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        let (addr, after) = rest.split_once(']')?;
        if !after.is_empty() {
            let port = after.strip_prefix(':')?;
            if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
        }
        if addr.is_empty() {
            return None;
        }
        return Some(addr.to_ascii_lowercase());
    }
    let (host, port_opt) = match trimmed.rsplit_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (trimmed, None),
    };
    if let Some(p) = port_opt {
        if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
    }
    if host.is_empty() {
        return None;
    }
    Some(host.to_ascii_lowercase())
}

fn is_loopback_host(host: &str) -> bool {
    let clean = host.trim().trim_start_matches('[').trim_end_matches(']');
    clean.eq_ignore_ascii_case("localhost") || clean == "127.0.0.1" || clean == "::1"
}

fn check_host(
    headers: &HashMap<String, String>,
    allowed_host: &str,
    extra_allowed_hosts: &[String],
) -> bool {
    let Some(raw) = headers.get("host") else {
        return false;
    };
    let Some(host) = extract_host_name(raw) else {
        return false;
    };
    // H6: explicit `platforms.api_server.extra.allowed_hosts` / `API_SERVER_ALLOWED_HOSTS`
    // allows LAN/reverse-proxy DNS names without widening bind host to `0.0.0.0`.
    if extra_allowed_hosts.iter().any(|allowed| {
        let clean = allowed.trim().trim_start_matches('[').trim_end_matches(']');
        clean == "*" || clean.eq_ignore_ascii_case(&host)
    }) {
        return true;
    }
    let bind_clean = allowed_host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']');
    if bind_clean == "0.0.0.0" || bind_clean == "::" {
        return host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':'));
    }
    if is_loopback_host(bind_clean) {
        return is_loopback_host(&host);
    }
    is_loopback_host(&host) || host.eq_ignore_ascii_case(bind_clean)
}

fn check_json_content_type(headers: &HashMap<String, String>) -> bool {
    let Some(ct) = headers.get("content-type") else {
        return false;
    };
    let media_type = ct.split(';').next().unwrap_or("").trim();
    media_type.eq_ignore_ascii_case("application/json")
}

fn has_body_header(headers: &HashMap<String, String>) -> bool {
    headers
        .get("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"))
        || headers
            .get("content-length")
            .and_then(|v| v.parse::<usize>().ok())
            .is_some_and(|n| n > 0)
}

async fn handle_http_connection(
    stream: TcpStream,
    peer_ip: std::net::IpAddr,
    state: GatewayState,
) -> std::io::Result<()> {
    // C2 + C3: register in the per-IP/global pre-auth tracker (evicting oldest stalled pre-auth
    // sockets instead of rejecting new legitimate clients) and validate Origin, Host, OPTIONS,
    // /health, and Bearer auth strictly on the HTTP head BEFORE reading or allocating any body.
    let pre_auth_guard = state.pre_auth.register(peer_ip);

    let mut reader = BufReader::new(stream);
    let mut headers = HashMap::new();
    let head = tokio::select! {
        biased;
        _ = pre_auth_guard.cancelled() => {
            // Evicted while stalled before authentication.
            return Ok(());
        }
        head = tokio::time::timeout(
            state.header_timeout,
            read_http_head(&mut reader, &mut headers),
        ) => head.unwrap_or_else(|_| {
            Err(ReadHttpError::new(408, "Request Timeout", "header read timed out"))
        }),
    };
    let (method, path) = match head {
        Ok(Some(head)) => head,
        Ok(None) => return Ok(()),
        Err(error) => {
            let origin = resolve_cors_origin(&headers, &state.cors_origins).unwrap_or_default();
            return write_early_json_cors(
                reader.into_inner(),
                error.status,
                error.reason,
                &json!({"error": error.message}),
                origin.as_deref(),
                &state.drains,
            )
            .await;
        }
    };

    // H5: resolve allowed Origin before Host check so valid-Origin browsers receive CORS headers
    // even on 403 Host errors.
    let cors_origin = match resolve_cors_origin(&headers, &state.cors_origins) {
        Ok(origin) => origin,
        Err(()) => {
            let raw = reader.into_inner();
            return write_early_json_cors(
                raw,
                403,
                "Forbidden",
                &json!({"error": "disallowed Origin header"}),
                None,
                &state.drains,
            )
            .await;
        }
    };
    let cors = cors_origin.as_deref();

    if !check_host(&headers, &state.allowed_host, &state.allowed_hosts) {
        let raw = reader.into_inner();
        return write_early_json_cors(
            raw,
            403,
            "Forbidden",
            &json!({"error": "disallowed Host header"}),
            cors,
            &state.drains,
        )
        .await;
    }

    // C6: answer browser CORS preflight OPTIONS after Host & Origin validation, before auth.
    if method == "OPTIONS" {
        let mut raw = reader.into_inner();
        return write_cors_preflight(&mut raw, cors).await;
    }

    if method == "GET" && path == "/health" {
        let mut raw = reader.into_inner();
        return write_json_cors(&mut raw, 200, "OK", &json!({"status": "ok"}), cors).await;
    }
    if method == "GET" && (path == "/" || path == "/dashboard") {
        let mut raw = reader.into_inner();
        return crate::gateway_dashboard::handle_dashboard_html(&mut raw).await;
    }

    if !check_auth(&headers, &state.api_key) {
        let raw = reader.into_inner();
        return write_early_json_cors(
            raw,
            401,
            "Unauthorized",
            &json!({"error": "unauthorized"}),
            cors,
            &state.drains,
        )
        .await;
    }

    // Authenticated: from here the connection counts against the limit for real clients instead.
    let Ok(_connection) = Arc::clone(&state.connections).try_acquire_owned() else {
        let raw = reader.into_inner();
        return write_early_json_cors(
            raw,
            503,
            "Service Unavailable",
            &json!({"error": "too many concurrent connections"}),
            cors,
            &state.drains,
        )
        .await;
    };
    drop(pre_auth_guard);

    let expects_json_body = method == "POST"
        && (has_body_header(&headers)
            || matches!(
                path.as_str(),
                "/v1/runs" | "/v1/chat/completions" | "/v1/responses"
            )
            || path.ends_with("/clarify")
            || path.ends_with("/approval"));

    if expects_json_body && !check_json_content_type(&headers) {
        let raw = reader.into_inner();
        return write_early_json_cors(
            raw,
            415,
            "Unsupported Media Type",
            &json!({"error": "Content-Type must be application/json"}),
            cors,
            &state.drains,
        )
        .await;
    }

    let body = if expects_json_body {
        match tokio::time::timeout(state.body_timeout, read_http_body(&mut reader, &headers)).await
        {
            Ok(Ok(b)) => b,
            Ok(Err(err)) => {
                let raw = reader.into_inner();
                return write_early_json_cors(
                    raw,
                    err.status,
                    err.reason,
                    &json!({"error": err.message}),
                    cors,
                    &state.drains,
                )
                .await;
            }
            Err(_) => {
                let raw = reader.into_inner();
                return write_early_json_cors(
                    raw,
                    408,
                    "Request Timeout",
                    &json!({"error": "body read timed out"}),
                    cors,
                    &state.drains,
                )
                .await;
            }
        }
    } else {
        Vec::new()
    };

    let mut raw = reader.into_inner();

    if method == "GET" && path == "/v1/dashboard/status" {
        return crate::gateway_dashboard::handle_dashboard_status(&mut raw, cors, &state).await;
    }
    if method == "GET" && path == "/v1/dashboard/sessions" {
        return crate::gateway_dashboard::handle_dashboard_sessions(&mut raw, cors, &state).await;
    }
    if let Some(sid) = path.strip_prefix("/v1/dashboard/sessions/") {
        if method == "GET" && !sid.is_empty() && !sid.contains('/') {
            return crate::gateway_dashboard::handle_dashboard_session_show(
                &mut raw, sid, cors, &state,
            )
            .await;
        }
    }

    if method == "GET" && path == "/v1/models" {
        return crate::gateway_openai::handle_list_models(&mut raw, cors, &state).await;
    }
    if let Some(model_id) = path.strip_prefix("/v1/models/") {
        if method == "GET" && !model_id.is_empty() && !model_id.contains('/') {
            return crate::gateway_openai::handle_get_model(&mut raw, model_id, cors, &state).await;
        }
    }
    if method == "POST" && path == "/v1/chat/completions" {
        return crate::gateway_openai::handle_chat_completions(
            &mut raw, &headers, &body, cors, state,
        )
        .await;
    }
    if method == "POST" && path == "/v1/responses" {
        return crate::gateway_openai::handle_responses(&mut raw, &headers, &body, cors, state)
            .await;
    }

    if method == "POST" && path == "/v1/runs" {
        return handle_create_run(&mut raw, &body, cors, state).await;
    }

    if let Some(rest) = path.strip_prefix("/v1/runs/") {
        if let Some(run_id) = rest.strip_suffix("/events") {
            if method == "GET" && !run_id.is_empty() && !run_id.contains('/') {
                return handle_run_events(&mut raw, run_id, cors, &state).await;
            }
        } else if let Some(run_id) = rest.strip_suffix("/stop") {
            if method == "POST" && !run_id.is_empty() && !run_id.contains('/') {
                return handle_run_stop(&mut raw, run_id, cors, &state).await;
            }
        } else if let Some(run_id) = rest.strip_suffix("/clarify") {
            if method == "POST" && !run_id.is_empty() && !run_id.contains('/') {
                return handle_run_clarify(&mut raw, run_id, &body, cors, &state).await;
            }
        } else if let Some(run_id) = rest.strip_suffix("/approval") {
            if method == "POST" && !run_id.is_empty() && !run_id.contains('/') {
                return handle_run_approval(&mut raw, run_id, &body, cors, &state).await;
            }
        } else if !rest.is_empty() && !rest.contains('/') && method == "GET" {
            return handle_run_status(&mut raw, rest, cors, &state).await;
        }
    }

    write_json_cors(
        &mut raw,
        404,
        "Not Found",
        &json!({"error": "not found"}),
        cors,
    )
    .await
}

#[derive(Deserialize)]
struct CreateRunBody {
    input: String,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    conversation_history: Option<Vec<Value>>,
    #[serde(default)]
    instructions: Option<String>,
    #[serde(default)]
    interactive_approvals: bool,
}

async fn handle_create_run(
    stream: &mut TcpStream,
    body: &[u8],
    cors: Option<&str>,
    state: GatewayState,
) -> std::io::Result<()> {
    let parsed: CreateRunBody = match serde_json::from_slice(body) {
        Ok(b) => b,
        Err(err) => {
            return write_json_cors(
                stream,
                400,
                "Bad Request",
                &json!({"error": format!("invalid JSON: {err}")}),
                cors,
            )
            .await;
        }
    };
    if parsed.input.trim().is_empty() {
        return write_json_cors(
            stream,
            400,
            "Bad Request",
            &json!({"error": "input must be non-empty"}),
            cors,
        )
        .await;
    }

    if let Some(ref history_items) = parsed.conversation_history {
        for item in history_items {
            let valid = item
                .as_object()
                .and_then(|obj| obj.get("role"))
                .and_then(Value::as_str)
                .is_some_and(|role| matches!(role, "user" | "assistant"));
            if !valid {
                return write_json_cors(
                    stream,
                    400,
                    "Bad Request",
                    &json!({"error": "conversation_history entries must be objects with role 'user' or 'assistant'"}),
                    cors,
                )
                .await;
            }
        }
    }

    let seq = state.counter.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let run_id = format!("run_{nanos:x}_{seq}");
    let session_id = parsed
        .session_id
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("sess_{nanos:x}_{seq}"));

    let entry = Arc::new(RunEntry::new(
        run_id.clone(),
        session_id.clone(),
        parsed.interactive_approvals,
    ));
    let overloaded = {
        let mut store = state.runs.lock().unwrap_or_else(|p| p.into_inner());
        if store.active_count() >= MAX_PENDING_RUNS {
            true
        } else {
            store.insert(run_id.clone(), Arc::clone(&entry));
            false
        }
    };
    if overloaded {
        return write_json_cors(
            stream,
            429,
            "Too Many Requests",
            &json!({"error": "too many active or queued runs"}),
            cors,
        )
        .await;
    }

    let session = {
        let mut sessions = state.sessions.lock().unwrap_or_else(|p| p.into_inner());
        sessions.get_or_create(&session_id)
    };

    let bg_state = state.clone();
    let bg_entry = Arc::clone(&entry);
    tokio::spawn(async move {
        execute_run(
            bg_state,
            session,
            bg_entry,
            parsed.input,
            parsed.conversation_history,
            parsed.instructions,
        )
        .await;
    });

    write_json_cors(
        stream,
        200,
        "OK",
        &json!({
            "run_id": run_id,
            "session_id": session_id,
            "status": "queued",
        }),
        cors,
    )
    .await
}

async fn handle_run_status(
    stream: &mut TcpStream,
    run_id: &str,
    cors: Option<&str>,
    state: &GatewayState,
) -> std::io::Result<()> {
    let entry = state
        .runs
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .by_id
        .get(run_id)
        .cloned();
    let Some(entry) = entry else {
        return write_json_cors(
            stream,
            404,
            "Not Found",
            &json!({"error": "run not found"}),
            cors,
        )
        .await;
    };
    let snap = entry.snapshot_status();
    entry.mark_terminal_fetched();
    write_json_cors(stream, 200, "OK", &snap, cors).await
}

async fn handle_run_stop(
    stream: &mut TcpStream,
    run_id: &str,
    cors: Option<&str>,
    state: &GatewayState,
) -> std::io::Result<()> {
    let entry = state
        .runs
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .by_id
        .get(run_id)
        .cloned();
    let Some(entry) = entry else {
        return write_json_cors(
            stream,
            404,
            "Not Found",
            &json!({"error": "run not found"}),
            cors,
        )
        .await;
    };
    let status = entry.request_stop();
    write_json_cors(
        stream,
        200,
        "OK",
        &json!({"run_id": run_id, "status": status}),
        cors,
    )
    .await
}

#[derive(Deserialize)]
struct ClarifyBody {
    #[serde(default)]
    request_id: Option<String>,
    #[serde(default)]
    prompt_id: Option<String>,
    execution_generation: u64,
    answer: String,
}

async fn handle_run_clarify(
    stream: &mut TcpStream,
    run_id: &str,
    body: &[u8],
    cors: Option<&str>,
    state: &GatewayState,
) -> std::io::Result<()> {
    let parsed: ClarifyBody = match serde_json::from_slice(body) {
        Ok(b) => b,
        Err(err) => {
            return write_json_cors(
                stream,
                400,
                "Bad Request",
                &json!({"error": format!("invalid JSON: {err}")}),
                cors,
            )
            .await;
        }
    };
    let Some(req_id) = parsed
        .request_id
        .or(parsed.prompt_id)
        .filter(|s| !s.is_empty())
    else {
        return write_json_cors(
            stream,
            400,
            "Bad Request",
            &json!({"error": "request_id is required"}),
            cors,
        )
        .await;
    };
    let entry = state
        .runs
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .by_id
        .get(run_id)
        .cloned();
    let Some(entry) = entry else {
        return write_json_cors(
            stream,
            404,
            "Not Found",
            &json!({"error": "run not found"}),
            cors,
        )
        .await;
    };
    if entry.submit_clarify(&req_id, parsed.execution_generation, parsed.answer) {
        write_json_cors(stream, 200, "OK", &json!({"status": "answered"}), cors).await
    } else {
        write_json_cors(
            stream,
            409,
            "Conflict",
            &json!({"error": "clarify request already settled"}),
            cors,
        )
        .await
    }
}

#[derive(Deserialize)]
struct ApprovalBody {
    #[serde(default)]
    approval_id: Option<String>,
    decision: String,
}

async fn handle_run_approval(
    stream: &mut TcpStream,
    run_id: &str,
    body: &[u8],
    cors: Option<&str>,
    state: &GatewayState,
) -> std::io::Result<()> {
    let parsed: ApprovalBody = match serde_json::from_slice(body) {
        Ok(b) => b,
        Err(err) => {
            return write_json_cors(
                stream,
                400,
                "Bad Request",
                &json!({"error": format!("invalid JSON: {err}")}),
                cors,
            )
            .await;
        }
    };
    let (label, decision) = match parsed.decision.trim().to_ascii_lowercase().as_str() {
        "allow_once" | "once" | "approve" | "approved" | "allow" => {
            ("approved", ApprovalDecision::Approved)
        }
        "deny" | "denied" | "reject" => ("denied", ApprovalDecision::Denied),
        other => {
            return write_json_cors(
                stream,
                400,
                "Bad Request",
                &json!({"error": format!("invalid decision '{other}' (expected approve/allow_once or deny)")}),
                cors,
            )
            .await;
        }
    };
    let entry = state
        .runs
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .by_id
        .get(run_id)
        .cloned();
    let Some(entry) = entry else {
        return write_json_cors(
            stream,
            404,
            "Not Found",
            &json!({"error": "run not found"}),
            cors,
        )
        .await;
    };
    if entry.submit_approval(parsed.approval_id.as_deref(), label, decision) {
        write_json_cors(
            stream,
            200,
            "OK",
            &json!({"status": "decided", "decision": label}),
            cors,
        )
        .await
    } else {
        write_json_cors(
            stream,
            409,
            "Conflict",
            &json!({"error": "approval request already settled"}),
            cors,
        )
        .await
    }
}

async fn handle_run_events(
    stream: &mut TcpStream,
    run_id: &str,
    cors: Option<&str>,
    state: &GatewayState,
) -> std::io::Result<()> {
    let entry = state
        .runs
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .by_id
        .get(run_id)
        .cloned();
    let Some(entry) = entry else {
        return write_json_cors(
            stream,
            404,
            "Not Found",
            &json!({"error": "run not found"}),
            cors,
        )
        .await;
    };

    let cors_headers = match cors {
        Some(origin) => format!("Access-Control-Allow-Origin: {origin}\r\nVary: Origin\r\n"),
        None => String::new(),
    };
    let headers = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\n{cors_headers}Connection: close\r\n\r\n"
    );
    write_all_timeout(stream, headers.as_bytes()).await?;
    flush_timeout(stream).await?;

    let mut cursor = 0usize;
    loop {
        let notified = entry.notify.notified();
        tokio::pin!(notified);
        // Register the waiter BEFORE checking `entry.inner` so notifications emitted right
        // after releasing the mutex can never be lost (which would stall SSE until keepalive).
        notified.as_mut().enable();
        let (batch, terminal) = {
            let guard = entry.inner.lock().unwrap_or_else(|p| p.into_inner());
            let start = guard.events.partition_point(|(seq, _)| *seq < cursor);
            let slice: Vec<Value> = guard
                .events
                .iter()
                .skip(start)
                .map(|(_, event)| event.clone())
                .collect();
            cursor = guard.next_seq;
            let done = is_terminal_status(guard.status);
            (slice, done)
        };
        let mut saw_terminal = false;
        for event in batch {
            if is_terminal_event_name(event["event"].as_str()) {
                saw_terminal = true;
            }
            let line = format!("data: {}\n\n", event);
            if write_all_timeout(stream, line.as_bytes()).await.is_err() {
                return Ok(());
            }
        }
        if flush_timeout(stream).await.is_err() {
            return Ok(());
        }
        if saw_terminal || terminal {
            entry.mark_terminal_fetched();
            return Ok(());
        }
        if tokio::time::timeout(Duration::from_secs(SSE_KEEPALIVE_SECS), notified)
            .await
            .is_err()
            && (write_all_timeout(stream, b": keepalive\n\n").await.is_err()
                || flush_timeout(stream).await.is_err())
        {
            return Ok(());
        }
    }
}

async fn execute_run(
    state: GatewayState,
    session: Arc<SessionEntry>,
    entry: Arc<RunEntry>,
    input: String,
    conversation_history: Option<Vec<Value>>,
    instructions: Option<String>,
) {
    // C3: ensure any unexpected panic marks the run failed with a terminal event instead of
    // hanging SSE streams forever.
    let mut finish_guard = RunFinishGuard::new(Arc::clone(&entry));

    // Serialize runs targeting the same session_id while allowing concurrent runs across sessions.
    // A run that is stopped while it waits for its turn does not wait any longer.
    let waited = until_cancelled(Some(&entry.cancel), async {
        let session_guard = session.lock.lock().await;
        // C2: enforce upstream's concurrent model-run cap (MAX_CONCURRENT_RUNS = 10).
        let permit = state.run_semaphore.acquire().await.ok()?;
        Some((session_guard, permit))
    })
    .await
    .flatten()
    .filter(|_| !entry.cancel.load(Ordering::SeqCst));
    let Some((_session_guard, _run_permit)) = waited else {
        entry.finish(
            "cancelled",
            None,
            0,
            0,
            json!({"event": "run.cancelled", "run_id": entry.run_id, "status": "cancelled"}),
        );
        finish_guard.mark_finished();
        return;
    };

    entry.set_status("running");

    let request = match chat::prepare_gateway_request(
        state.home.as_deref(),
        &state.root,
        input,
        entry.session_id.clone(),
        instructions,
    ) {
        Ok(req) => req,
        Err(err) => {
            entry.finish(
                "failed",
                Some(err.clone()),
                0,
                0,
                json!({"event": "run.failed", "run_id": entry.run_id, "status": "failed", "error": err}),
            );
            finish_guard.mark_finished();
            return;
        }
    };

    let (mut history, mut db_session_id, mut caller_compaction) = {
        let guard = session.state.lock().unwrap_or_else(|p| p.into_inner());
        (
            guard.history.clone(),
            guard.db_session_id.clone(),
            guard.caller_compaction.clone(),
        )
    };

    let event_entry = Arc::clone(&entry);
    let mut thought = String::new();
    let approve_entry = Arc::clone(&entry);
    let cancel_flag = Arc::clone(&entry.cancel);

    let turn_res = chat::run_gateway_turn(
        state.home.as_deref(),
        request,
        &mut history,
        &mut db_session_id,
        &mut caller_compaction,
        conversation_history,
        state.mcp_pool.as_ref(),
        cancel_flag.as_ref(),
        move |event| match event {
            TurnEvent::Reasoning(delta) => thought.push_str(delta),
            TurnEvent::Text(delta) if !delta.is_empty() => {
                event_entry.push_thought(&mut thought);
                event_entry.push_delta(delta);
            }
            TurnEvent::ToolStarted {
                name,
                call_id,
                detail,
            } => {
                event_entry.push_thought(&mut thought);
                event_entry.push_event(json!({
                    "event": "tool.started",
                    "run_id": event_entry.run_id,
                    "tool": name,
                    "call_id": call_id,
                    "tool_call_id": call_id,
                    "preview": detail.unwrap_or(""),
                }));
            }
            TurnEvent::ToolFinished {
                name,
                call_id,
                succeeded,
                summary,
                duration,
            } => {
                let duration_secs = (duration.as_secs_f64() * 1000.0).round() / 1000.0;
                event_entry.push_event(json!({
                    "event": "tool.completed",
                    "run_id": event_entry.run_id,
                    "tool": name,
                    "call_id": call_id,
                    "tool_call_id": call_id,
                    "preview": summary.unwrap_or(""),
                    "duration": duration_secs,
                    "is_error": !succeeded,
                    "error": !succeeded,
                }));
            }
            _ => {}
        },
        move |req: ApprovalRequest| {
            let entry = Arc::clone(&approve_entry);
            async move { handle_gateway_approval(entry, req).await }
        },
    )
    .await;

    // The session lock is held, so runs of one session write its link in order.
    if let (Some(home), Some(db_id)) = (state.home.as_deref(), db_session_id.clone()) {
        let links = home.join("cache").join("gateway_sessions");
        let session_id = entry.session_id.clone();
        let written =
            tokio::task::spawn_blocking(move || write_session_link(&links, &session_id, &db_id))
                .await;
        if let Ok(Err(error)) = written {
            eprintln!("gateway session link save failed: {error}");
        }
    }
    {
        let mut guard = session.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.history = history;
        guard.db_session_id = db_session_id;
        guard.caller_compaction = caller_compaction;
    }

    match turn_res {
        Ok(res) => match res.status {
            GatewayTurnStatus::Completed => {
                if entry.cancel.load(Ordering::SeqCst) {
                    entry.finish(
                        "cancelled",
                        Some(res.output.clone()),
                        res.input_tokens,
                        res.output_tokens,
                        json!({
                            "event": "run.cancelled",
                            "run_id": entry.run_id,
                            "status": "cancelled",
                        }),
                    );
                } else {
                    entry.finish(
                        "completed",
                        Some(res.output.clone()),
                        res.input_tokens,
                        res.output_tokens,
                        json!({
                            "event": "run.completed",
                            "run_id": entry.run_id,
                            "status": "completed",
                            "output": res.output,
                            "usage": {
                                "input_tokens": res.input_tokens,
                                "output_tokens": res.output_tokens,
                            }
                        }),
                    );
                }
            }
            GatewayTurnStatus::Interrupted => {
                let status = if entry.cancel.load(Ordering::SeqCst) {
                    "cancelled"
                } else {
                    "interrupted"
                };
                let event_name = if status == "cancelled" {
                    "run.cancelled"
                } else {
                    "run.interrupted"
                };
                entry.finish(
                    status,
                    Some(res.output.clone()),
                    res.input_tokens,
                    res.output_tokens,
                    json!({
                        "event": event_name,
                        "run_id": entry.run_id,
                        "status": status,
                        "output": res.output,
                    }),
                );
            }
            GatewayTurnStatus::Failed(err) => {
                entry.finish(
                    "failed",
                    Some(err.clone()),
                    res.input_tokens,
                    res.output_tokens,
                    json!({
                        "event": "run.failed",
                        "run_id": entry.run_id,
                        "status": "failed",
                        "error": err,
                        "iteration_limit": res.iteration_limit,
                    }),
                );
            }
        },
        Err(err) => {
            entry.finish(
                "failed",
                Some(err.clone()),
                0,
                0,
                json!({
                    "event": "run.failed",
                    "run_id": entry.run_id,
                    "status": "failed",
                    "error": err,
                }),
            );
        }
    }
    finish_guard.mark_finished();
}

async fn handle_gateway_approval(entry: Arc<RunEntry>, req: ApprovalRequest) -> ApprovalDecision {
    if !matches!(req.action, ApprovalAction::Clarify) {
        if !entry.interactive_approvals {
            // Non-clarify approvals are already handled by ApprovalPolicy (e.g. `approvals.mode: off`
            // approves non-hardline actions without calling this callback). Unless the run opted
            // into `interactive_approvals`, deny prompts without an interactive terminal.
            return ApprovalDecision::Denied;
        }
        let action_label = match req.action {
            ApprovalAction::CreateFile => "create_file",
            ApprovalAction::ReplaceFile => "replace_file",
            ApprovalAction::RunCommand => "run_command",
            ApprovalAction::RunCode => "run_code",
            ApprovalAction::ManageSkills => "manage_skills",
            ApprovalAction::McpCall => "mcp_call",
            ApprovalAction::Clarify => "clarify",
        };
        let (tx, rx) = oneshot::channel::<ApprovalDecision>();
        let Some(approval_id) = ({
            let mut guard = entry.inner.lock().unwrap_or_else(|p| p.into_inner());
            if entry.cancel.load(Ordering::SeqCst)
                || guard.status == "stopping"
                || is_terminal_status(guard.status)
            {
                None
            } else {
                guard.approval_generation += 1;
                let aid = format!("approval_{}", guard.approval_generation);
                guard.pending_approval = Some(PendingApproval {
                    approval_id: aid.clone(),
                    tx,
                });
                guard.status = "waiting_for_approval";
                guard.push_bounded_event(json!({
                    "event": "approval.request",
                    "run_id": entry.run_id,
                    "approval_id": aid,
                    "action": action_label,
                    "target": req.target,
                    "content": req.content,
                }));
                Some(aid)
            }
        }) else {
            return ApprovalDecision::Denied;
        };
        entry.notify.notify_waiters();
        let timeout_secs = req.timeout_secs.max(1);
        let decision =
            match tokio::time::timeout(Duration::from_secs(u64::from(timeout_secs)), rx).await {
                Ok(Ok(d)) => d,
                Ok(Err(_)) => ApprovalDecision::Denied,
                Err(_) => {
                    let mut guard = entry.inner.lock().unwrap_or_else(|p| p.into_inner());
                    if guard
                        .pending_approval
                        .as_ref()
                        .is_some_and(|p| p.approval_id == approval_id)
                    {
                        guard.pending_approval = None;
                        guard.push_bounded_event(json!({
                            "event": "approval.settled",
                            "run_id": entry.run_id,
                            "approval_id": approval_id,
                            "decision": "timed_out",
                        }));
                        if guard.status == "waiting_for_approval" {
                            guard.status = "running";
                        }
                    }
                    drop(guard);
                    entry.notify.notify_waiters();
                    ApprovalDecision::TimedOut
                }
            };
        return decision;
    }
    let questions: Vec<Value> = match serde_json::from_str(&req.content) {
        Ok(Value::Array(items)) if !items.is_empty() => items,
        _ => return ApprovalDecision::Unavailable,
    };

    let mut answers = serde_json::Map::new();
    let timeout_secs = req.timeout_secs;
    for (idx, q) in questions.iter().enumerate() {
        if entry.cancel.load(Ordering::SeqCst) {
            return ApprovalDecision::Denied;
        }
        let qid = q["qid"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| format!("q{idx}"));
        let question_text = q["question"].as_str().unwrap_or("").trim().to_owned();
        if question_text.is_empty() {
            continue;
        }
        let choices = q.get("choices").cloned().filter(|v| v.is_array());
        let multi_select = q["multi_select"].as_bool().unwrap_or(false);

        let (tx, rx) = oneshot::channel::<String>();
        let Some((prompt_id, generation)) = ({
            let mut guard = entry.inner.lock().unwrap_or_else(|p| p.into_inner());
            // H3: check cancellation atomically under the same lock as `request_stop` so a
            // concurrent `/stop` can never race between cancel check and installing `pending_clarify`.
            if entry.cancel.load(Ordering::SeqCst)
                || guard.status == "stopping"
                || is_terminal_status(guard.status)
            {
                None
            } else {
                guard.clarify_generation += 1;
                let gen = guard.clarify_generation;
                let pid = format!("clarify_{gen}_{idx}");
                guard.pending_clarify = Some(PendingClarify {
                    prompt_id: pid.clone(),
                    generation: gen,
                    tx,
                });
                guard.status = "waiting_for_approval";
                let mut ev = json!({
                    "event": "clarify.request",
                    "run_id": entry.run_id,
                    "prompt_id": pid,
                    "execution_generation": gen,
                    "question": question_text,
                    "multi_select": multi_select,
                });
                if let Some(ch) = choices {
                    ev["choices"] = ch;
                }
                guard.push_bounded_event(ev);
                Some((pid, gen))
            }
        }) else {
            return ApprovalDecision::Denied;
        };
        entry.notify.notify_waiters();

        let wait_result = if timeout_secs > 0 {
            match tokio::time::timeout(Duration::from_secs(u64::from(timeout_secs)), rx).await {
                Ok(Ok(ans)) => Ok(ans),
                Ok(Err(_)) => Err("cancelled"),
                Err(_) => Err("timed_out"),
            }
        } else {
            rx.await.map_err(|_| "cancelled")
        };

        match wait_result {
            Ok(ans) => {
                // Passed on as typed, the word "skip" too; a blank answer skips the question.
                answers.insert(qid, Value::String(ans));
            }
            Err(reason) => {
                {
                    let mut guard = entry.inner.lock().unwrap_or_else(|p| p.into_inner());
                    if guard
                        .pending_clarify
                        .as_ref()
                        .is_some_and(|p| p.prompt_id == prompt_id && p.generation == generation)
                    {
                        guard.pending_clarify = None;
                        guard.push_bounded_event(json!({
                            "event": "clarify.settled",
                            "run_id": entry.run_id,
                            "prompt_id": prompt_id,
                        }));
                    }
                    if guard.status == "waiting_for_approval" {
                        guard.status = "running";
                    }
                }
                entry.notify.notify_waiters();
                if reason == "timed_out" {
                    return ApprovalDecision::TimedOut;
                }
                return ApprovalDecision::Denied;
            }
        }
    }

    let reply = json!({
        "answers": answers,
        "outcome": "submitted",
    });
    ApprovalDecision::Answered(reply.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    async fn http_call(
        addr: std::net::SocketAddr,
        method: &str,
        path: &str,
        token: Option<&str>,
        body: Option<&Value>,
    ) -> (u16, String) {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let body_bytes = body
            .map(|v| serde_json::to_vec(v).unwrap())
            .unwrap_or_default();
        let mut req =
            format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n");
        if let Some(tok) = token {
            req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
        }
        if body.is_some() {
            req.push_str("Content-Type: application/json\r\n");
            req.push_str(&format!("Content-Length: {}\r\n", body_bytes.len()));
        }
        req.push_str("\r\n");
        stream.write_all(req.as_bytes()).await.unwrap();
        if !body_bytes.is_empty() {
            stream.write_all(&body_bytes).await.unwrap();
        }
        stream.flush().await.unwrap();

        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await.unwrap();
        let text = String::from_utf8_lossy(&raw).into_owned();
        let (head, rest) = text.split_once("\r\n\r\n").unwrap();
        let status: u16 = head
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        (status, rest.to_owned())
    }

    async fn http_json(
        addr: std::net::SocketAddr,
        method: &str,
        path: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> (u16, Value) {
        let (st, raw) = http_call(addr, method, path, token, body.as_ref()).await;
        let parsed = serde_json::from_str(&raw).unwrap_or(Value::String(raw));
        (st, parsed)
    }

    async fn raw_http_exchange(addr: std::net::SocketAddr, payload: &[u8]) -> String {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream.write_all(payload).await.unwrap();
        stream.flush().await.unwrap();
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.unwrap();
        String::from_utf8_lossy(&buf).into_owned()
    }

    fn parse_sse_events(raw: &str) -> Vec<Value> {
        raw.lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .filter_map(|data| serde_json::from_str::<Value>(data.trim()).ok())
            .collect()
    }

    struct TempDirGuard(PathBuf);
    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path =
                std::env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id()));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn gateway_api_matches_aurumai_relay_contract_for_tools_replay_clarify_and_stop() {
        // 1. Mock OpenAI Chat Completions server handling 3 scenarios:
        //    - Run 1 (tool call + final answer + instructions dedup + conversation_history)
        //    - Run 2 (clarify question -> receives answer -> completes)
        //    - Run 3 (clarify question -> stopped via POST /v1/runs/{id}/stop)
        let llm_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let llm_addr = llm_listener.local_addr().unwrap();
        let recorded_reqs = Arc::new(StdMutex::new(Vec::<Value>::new()));
        let recorded_srv = Arc::clone(&recorded_reqs);
        let llm_step = Arc::new(AtomicUsize::new(0));
        let llm_step_srv = Arc::clone(&llm_step);

        let llm_task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = llm_listener.accept().await else {
                    break;
                };
                let recorded_conn = Arc::clone(&recorded_srv);
                let step_conn = Arc::clone(&llm_step_srv);
                tokio::spawn(async move {
                    let mut reader = BufReader::new(stream);
                    let Ok(Some(req)) = read_http_request(
                        &mut reader,
                        Duration::from_secs(30),
                        Duration::from_secs(30),
                    )
                    .await
                    else {
                        return;
                    };
                    let mut raw = reader.into_inner();
                    let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
                    recorded_conn.lock().unwrap().push(body);
                    let idx = step_conn.fetch_add(1, Ordering::SeqCst);
                    let reply = match idx {
                        // Run 1, step 0: call read_file
                        0 => json!({
                            "choices": [{
                                "message": {
                                    "role": "assistant",
                                    "content": null,
                                    "tool_calls": [{
                                        "id": "call_read_1",
                                        "type": "function",
                                        "function": {
                                            "name": "read_file",
                                            "arguments": "{\"path\":\"hello.txt\"}"
                                        }
                                    }]
                                },
                                "finish_reason": "tool_calls"
                            }],
                            "usage": {"prompt_tokens": 10, "completion_tokens": 5}
                        }),
                        // Run 1, step 1: final text answer
                        1 => json!({
                            "choices": [{
                                "message": {"role": "assistant", "content": "File says hi!"},
                                "finish_reason": "stop"
                            }],
                            "usage": {"prompt_tokens": 20, "completion_tokens": 6}
                        }),
                        // Run 2, step 0: ask clarify question
                        2 => json!({
                            "choices": [{
                                "message": {
                                    "role": "assistant",
                                    "content": null,
                                    "tool_calls": [{
                                        "id": "call_clarify_1",
                                        "type": "function",
                                        "function": {
                                            "name": "clarify",
                                            "arguments": "{\"questions\":[{\"question\":\"Which format?\",\"choices\":[\"CSV\",\"JSON\"]}]}"
                                        }
                                    }]
                                },
                                "finish_reason": "tool_calls"
                            }],
                            "usage": {"prompt_tokens": 12, "completion_tokens": 8}
                        }),
                        // Run 2, step 1: echo user's clarify choice
                        3 => json!({
                            "choices": [{
                                "message": {"role": "assistant", "content": "Format chosen: JSON"},
                                "finish_reason": "stop"
                            }],
                            "usage": {"prompt_tokens": 18, "completion_tokens": 5}
                        }),
                        // Run 3, step 0: ask clarify question (will be stopped via /stop)
                        4 => json!({
                            "choices": [{
                                "message": {
                                    "role": "assistant",
                                    "content": null,
                                    "tool_calls": [{
                                        "id": "call_clarify_stop",
                                        "type": "function",
                                        "function": {
                                            "name": "clarify",
                                            "arguments": "{\"questions\":[{\"question\":\"Wait forever?\"}]}"
                                        }
                                    }]
                                },
                                "finish_reason": "tool_calls"
                            }]
                        }),
                        _ => json!({
                            "choices": [{
                                "message": {"role": "assistant", "content": "Stopped"},
                                "finish_reason": "stop"
                            }]
                        }),
                    };
                    let _ = write_json(&mut raw, 200, "OK", &reply).await;
                });
            }
        });

        // 2. Profile + workspace matching AurumAI's config.yaml
        let workspace = TempDirGuard::new("hsr-gw-test");
        let profile = workspace.path().join(".hermes");
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::write(workspace.path().join("hello.txt"), "hello aurum\n").unwrap();
        let cfg = json!({
            "model": {
                "provider": "custom",
                "base_url": format!("http://{llm_addr}/v1"),
                "default": "fixture-model",
                "api_key": "sess-token"
            },
            "display": {"streaming": false},
            "approvals": {"mode": "off"},
            "agent": {
                "clarify_timeout": 30,
                "system_prompt": "SANDBOX_NOTE_UNIQUE",
                "image_input_mode": "text"
            },
            "platform_toolsets": {"api_server": ["hermes-api-server", "clarify"]},
            "platforms": {
                "api_server": {
                    "enabled": true,
                    "extra": {"host": "127.0.0.1", "port": 8642, "key": "test-api-key-0123456789"}
                }
            }
        });
        std::fs::write(profile.join("config.yaml"), cfg.to_string()).unwrap();

        let gw_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gw_addr = gw_listener.local_addr().unwrap();
        let gw_home = profile.clone();
        let gw_root = hermes_runtime::paths::canonical(workspace.path()).unwrap();
        let gw_task = tokio::spawn(async move {
            let _ = serve_on_listener_with_options(
                gw_listener,
                Some(gw_home),
                gw_root,
                "test-api-key-0123456789".to_owned(),
                "127.0.0.1".to_owned(),
                Vec::new(),
                Vec::new(),
                Arc::new(McpPool::new()),
                Duration::from_secs(HTTP_HEADER_TIMEOUT_SECS),
                Duration::from_secs(HTTP_BODY_TIMEOUT_SECS),
            )
            .await;
        });

        // 3. Health check without auth
        let (st, body) = http_call(gw_addr, "GET", "/health", None, None).await;
        assert_eq!(st, 200, "{body}");

        // 4. Unauthorized without Bearer key
        let (st, _) = http_call(
            gw_addr,
            "POST",
            "/v1/runs",
            None,
            Some(&json!({"input": "hi"})),
        )
        .await;
        assert_eq!(st, 401);

        // 5. Run 1: tool call + SSE stream + replay + conversation_history + instructions dedup
        let (st, body) = http_call(
            gw_addr,
            "POST",
            "/v1/runs",
            Some("test-api-key-0123456789"),
            Some(&json!({
                "input": "Read hello.txt",
                "session_id": "sess-1",
                "conversation_history": [
                    {"role": "user", "content": "Prior question"},
                    {"role": "assistant", "content": "Prior answer"}
                ],
                "instructions": "SANDBOX_NOTE_UNIQUE"
            })),
        )
        .await;
        assert_eq!(st, 200, "{body}");
        let run1: Value = serde_json::from_str(&body).unwrap();
        let run1_id = run1["run_id"].as_str().unwrap().to_owned();

        let (st, sse1) = http_call(
            gw_addr,
            "GET",
            &format!("/v1/runs/{run1_id}/events"),
            Some("test-api-key-0123456789"),
            None,
        )
        .await;
        assert_eq!(st, 200);
        let events1 = parse_sse_events(&sse1);
        assert!(
            events1.iter().any(|e| {
                e["event"] == "tool.started"
                    && e["tool"] == "read_file"
                    && e["call_id"] == "call_read_1"
                    && e["tool_call_id"] == "call_read_1"
                    && e["preview"]
                        .as_str()
                        .is_some_and(|p| p.contains("hello.txt"))
            }),
            "{events1:?}"
        );
        assert!(
            events1.iter().any(|e| {
                e["event"] == "tool.completed"
                    && e["tool"] == "read_file"
                    && e["call_id"] == "call_read_1"
                    && e["tool_call_id"] == "call_read_1"
                    && e["is_error"] == false
                    && e["error"] == false
                    && e["duration"].as_f64().is_some_and(|d| d >= 0.0)
                    && e["preview"].is_string()
            }),
            "{events1:?}"
        );
        assert!(
            events1.iter().any(|e| e["event"] == "run.completed"),
            "{events1:?}"
        );

        // Reattach to /events replays the full stream from start.
        let (st, sse1_replay) = http_call(
            gw_addr,
            "GET",
            &format!("/v1/runs/{run1_id}/events"),
            Some("test-api-key-0123456789"),
            None,
        )
        .await;
        assert_eq!(st, 200);
        assert_eq!(parse_sse_events(&sse1_replay), events1);

        let (st, status1_raw) = http_call(
            gw_addr,
            "GET",
            &format!("/v1/runs/{run1_id}"),
            Some("test-api-key-0123456789"),
            None,
        )
        .await;
        assert_eq!(st, 200);
        let status1: Value = serde_json::from_str(&status1_raw).unwrap();
        assert_eq!(status1["status"], "completed");
        assert_eq!(status1["output"], "File says hi!");
        assert_eq!(status1["usage"]["input_tokens"], 30);
        assert_eq!(status1["usage"]["output_tokens"], 11);

        // Verify conversation_history was seeded and SANDBOX_NOTE_UNIQUE was not duplicated.
        {
            let reqs = recorded_reqs.lock().unwrap();
            let first_msgs = reqs[0]["messages"].as_array().unwrap();
            assert!(
                first_msgs
                    .iter()
                    .any(|m| m["content"].as_str() == Some("Prior question")),
                "{first_msgs:?}"
            );
            let sys_text = first_msgs[0]["content"].as_str().unwrap();
            assert_eq!(
                sys_text.matches("SANDBOX_NOTE_UNIQUE").count(),
                1,
                "instructions matching agent.system_prompt must not be duplicated"
            );
        }

        // 6. Run 2: clarify request -> POST /clarify (200) -> duplicate POST /clarify (409) -> completed
        let (st, body) = http_call(
            gw_addr,
            "POST",
            "/v1/runs",
            Some("test-api-key-0123456789"),
            Some(&json!({"input": "Ask me format", "session_id": "sess-2"})),
        )
        .await;
        assert_eq!(st, 200, "{body}");
        let run2_id = serde_json::from_str::<Value>(&body).unwrap()["run_id"]
            .as_str()
            .unwrap()
            .to_owned();

        // Poll status until waiting_for_approval, then read SSE prefix for prompt_id & generation.
        let mut req_stream = TcpStream::connect(gw_addr).await.unwrap();
        let req_str = format!(
            "GET /v1/runs/{run2_id}/events HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer test-api-key-0123456789\r\nConnection: close\r\n\r\n"
        );
        req_stream.write_all(req_str.as_bytes()).await.unwrap();
        let mut sse_reader = BufReader::new(req_stream);
        // Skip HTTP headers
        loop {
            let mut l = String::new();
            sse_reader.read_line(&mut l).await.unwrap();
            if l == "\r\n" || l.is_empty() {
                break;
            }
        }
        let mut prompt_id = String::new();
        let mut saw_settled = false;
        let mut saw_completed = false;
        loop {
            let mut line = String::new();
            let n = tokio::time::timeout(Duration::from_secs(30), sse_reader.read_line(&mut line))
                .await
                .expect("timed out waiting for SSE event")
                .unwrap();
            if n == 0 {
                break;
            }
            if let Some(data) = line.strip_prefix("data:") {
                let ev: Value = serde_json::from_str(data.trim()).unwrap();
                match ev["event"].as_str() {
                    Some("clarify.request") => {
                        prompt_id = ev["prompt_id"].as_str().unwrap().to_owned();
                        let gen = ev["execution_generation"].as_u64().unwrap();
                        assert_eq!(ev["question"], "Which format?");
                        let (cst, _) = http_call(
                            gw_addr,
                            "POST",
                            &format!("/v1/runs/{run2_id}/clarify"),
                            Some("test-api-key-0123456789"),
                            Some(&json!({
                                "request_id": prompt_id,
                                "execution_generation": gen,
                                "answer": "JSON"
                            })),
                        )
                        .await;
                        assert_eq!(cst, 200);
                        // Second answer for same settled question must return 409 Conflict.
                        let (dup_st, _) = http_call(
                            gw_addr,
                            "POST",
                            &format!("/v1/runs/{run2_id}/clarify"),
                            Some("test-api-key-0123456789"),
                            Some(&json!({
                                "request_id": prompt_id,
                                "execution_generation": gen,
                                "answer": "CSV"
                            })),
                        )
                        .await;
                        assert_eq!(dup_st, 409);
                    }
                    Some("clarify.settled") => {
                        assert_eq!(ev["prompt_id"], prompt_id);
                        saw_settled = true;
                    }
                    Some("run.completed") => {
                        assert_eq!(ev["output"], "Format chosen: JSON");
                        saw_completed = true;
                        break;
                    }
                    _ => {}
                }
            }
        }
        assert!(saw_settled && saw_completed);

        // 7. Run 3: POST /stop cancels a run waiting on clarify and emits clarify.settled + terminal event.
        let (st, body) = http_call(
            gw_addr,
            "POST",
            "/v1/runs",
            Some("test-api-key-0123456789"),
            Some(&json!({"input": "Block on question", "session_id": "sess-3"})),
        )
        .await;
        assert_eq!(st, 200, "{body}");
        let run3_id = serde_json::from_str::<Value>(&body).unwrap()["run_id"]
            .as_str()
            .unwrap()
            .to_owned();

        // Wait until waiting_for_approval
        for _ in 0..50 {
            let (_, sraw) = http_call(
                gw_addr,
                "GET",
                &format!("/v1/runs/{run3_id}"),
                Some("test-api-key-0123456789"),
                None,
            )
            .await;
            let sv: Value = serde_json::from_str(&sraw).unwrap();
            if sv["status"] == "waiting_for_approval" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let (st, stop_body) = http_call(
            gw_addr,
            "POST",
            &format!("/v1/runs/{run3_id}/stop"),
            Some("test-api-key-0123456789"),
            Some(&json!({})),
        )
        .await;
        assert_eq!(st, 200, "{stop_body}");

        let (st, sse3) = http_call(
            gw_addr,
            "GET",
            &format!("/v1/runs/{run3_id}/events"),
            Some("test-api-key-0123456789"),
            None,
        )
        .await;
        assert_eq!(st, 200);
        let events3 = parse_sse_events(&sse3);
        assert!(
            events3.iter().any(|e| e["event"] == "clarify.settled"),
            "{events3:?}"
        );
        assert!(
            events3.iter().any(|e| {
                matches!(
                    e["event"].as_str(),
                    Some("run.cancelled" | "run.interrupted")
                )
            }),
            "{events3:?}"
        );

        gw_task.abort();
        llm_task.abort();
    }

    async fn raw_http(addr: std::net::SocketAddr, raw_req: &[u8]) -> (u16, String) {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream.write_all(raw_req).await.unwrap();
        stream.flush().await.unwrap();
        let mut out = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut out)).await;
        let text = String::from_utf8_lossy(&out).into_owned();
        let status = text
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(0);
        let body = text
            .split_once("\r\n\r\n")
            .map(|(_, b)| b.to_owned())
            .unwrap_or_default();
        (status, body)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gateway_security_rejects_missing_short_or_empty_key_disabled_config_and_csrf_headers()
    {
        // 1. Key validation (B1 + H1): missing, empty, short, placeholders, and low-entropy refused.
        assert!(validate_api_key(None).is_err());
        assert!(validate_api_key(Some("")).is_err());
        assert!(validate_api_key(Some("x")).is_err());
        assert!(validate_api_key(Some("123456789012345")).is_err());
        assert!(validate_api_key(Some("your_api_key_here")).is_err());
        assert!(validate_api_key(Some("changeme-please-1234")).is_err());
        assert!(validate_api_key(Some("aaaaaaaaaaaaaaaa")).is_err());
        assert!(validate_api_key(Some("abababababababab")).is_err());
        assert!(validate_api_key(Some("1234567890123456")).is_ok());

        // 2. serve() refuses missing key, short key, `--key ""` overriding config key, and `enabled: false` (B1 + H1).
        let ws = TempDirGuard::new("hsr-gw-sec");
        let prof = ws.path().join(".hermes");
        std::fs::create_dir_all(&prof).unwrap();
        std::fs::write(
            prof.join("config.yaml"),
            json!({
                "platforms": {
                    "api_server": {
                        "enabled": true,
                        "extra": {"host": "127.0.0.1", "port": 0, "key": "valid-config-key-12345"}
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let err_empty_override = serve(
            Some(&prof),
            RunArgs {
                host: Some("127.0.0.1".into()),
                port: Some(0),
                key: Some(String::new()),
                only: None,
            },
        )
        .await
        .unwrap_err();
        assert!(err_empty_override.contains("empty"), "{err_empty_override}");

        let err_short_override = serve(
            Some(&prof),
            RunArgs {
                host: Some("127.0.0.1".into()),
                port: Some(0),
                key: Some("x".into()),
                only: None,
            },
        )
        .await
        .unwrap_err();
        assert!(err_short_override.contains("16"), "{err_short_override}");

        std::fs::write(
            prof.join("config.yaml"),
            json!({
                "platforms": {
                    "api_server": {
                        "enabled": false,
                        "extra": {"host": "127.0.0.1", "port": 0, "key": "valid-config-key-12345"}
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let err_disabled = serve(Some(&prof), RunArgs::default()).await.unwrap_err();
        assert!(err_disabled.contains("enabled is false"), "{err_disabled}");

        std::fs::write(
            prof.join("config.yaml"),
            json!({
                "platforms": {
                    "api_server": {
                        "enabled": true,
                        "extra": {"host": "0.0.0.0", "port": 0}
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let err_no_key = serve(Some(&prof), RunArgs::default()).await.unwrap_err();
        assert!(err_no_key.contains("16"), "{err_no_key}");

        // 3. Live listener checks Origin, Host, Content-Type, Bearer auth, and conversation_history roles.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let valid_key = "valid-gateway-key-0123456789";
        let gw = tokio::spawn(async move {
            let _ = serve_on_listener_with_options(
                listener,
                Some(prof),
                ws.path().to_path_buf(),
                valid_key.to_owned(),
                "127.0.0.1".to_owned(),
                vec!["hermes.lan".to_owned()],
                vec!["https://allowed.example".to_owned()],
                Arc::new(McpPool::new()),
                Duration::from_secs(5),
                Duration::from_secs(5),
            )
            .await;
        });

        // C2: unauthenticated POST with spoofed 8 MiB Content-Length and 0 body bytes must fail
        // immediately with 401 on the head without waiting for body or allocating 8 MiB.
        let mut spoof_stream = TcpStream::connect(addr).await.unwrap();
        spoof_stream
            .write_all(
                b"POST /v1/runs HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: 8388608\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        spoof_stream.flush().await.unwrap();
        let mut spoof_resp = Vec::new();
        tokio::time::timeout(
            Duration::from_secs(2),
            spoof_stream.read_to_end(&mut spoof_resp),
        )
        .await
        .expect("unauthenticated spoofed Content-Length must reject immediately")
        .unwrap();
        assert!(
            String::from_utf8_lossy(&spoof_resp).starts_with("HTTP/1.1 401"),
            "expected 401 before reading body, got: {}",
            String::from_utf8_lossy(&spoof_resp)
        );

        // C6: OPTIONS preflight with allowed Origin returns 204 + ACAO/ACAM/ACAH without auth;
        // disallowed Origin returns 403.
        let mut preflight_ok = TcpStream::connect(addr).await.unwrap();
        preflight_ok
            .write_all(
                b"OPTIONS /v1/runs HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: https://allowed.example\r\nAccess-Control-Request-Method: POST\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        let mut pf_raw = Vec::new();
        preflight_ok.read_to_end(&mut pf_raw).await.unwrap();
        let pf_text = String::from_utf8_lossy(&pf_raw);
        assert!(pf_text.starts_with("HTTP/1.1 204"), "{pf_text}");
        assert!(
            pf_text.contains("Access-Control-Allow-Origin: https://allowed.example"),
            "{pf_text}"
        );
        assert!(
            pf_text.contains("Access-Control-Allow-Headers: Authorization, Content-Type"),
            "{pf_text}"
        );

        let (st_pf_bad, _) = raw_http(
            addr,
            b"OPTIONS /v1/runs HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: https://evil.example\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert_eq!(st_pf_bad, 403);

        // C6 + H6: GET /health with allowed LAN Host (`allowed_hosts`) and allowed Origin returns
        // 200 with `Access-Control-Allow-Origin` and `Vary: Origin`.
        let mut lan_req = TcpStream::connect(addr).await.unwrap();
        lan_req
            .write_all(
                b"GET /health HTTP/1.1\r\nHost: hermes.lan:8642\r\nOrigin: https://allowed.example\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        let mut lan_raw = Vec::new();
        lan_req.read_to_end(&mut lan_raw).await.unwrap();
        let lan_text = String::from_utf8_lossy(&lan_raw);
        assert!(lan_text.starts_with("HTTP/1.1 200"), "{lan_text}");
        assert!(
            lan_text.contains("Access-Control-Allow-Origin: https://allowed.example"),
            "{lan_text}"
        );
        assert!(lan_text.contains("Vary: Origin"), "{lan_text}");

        // Disallowed Origin -> 403
        let (st, _) = raw_http(
            addr,
            format!(
                "POST /v1/runs HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: https://evil.example\r\nAuthorization: Bearer {valid_key}\r\nContent-Type: application/json\r\nContent-Length: 14\r\nConnection: close\r\n\r\n{{\"input\":\"hi\"}}"
            )
            .as_bytes(),
        )
        .await;
        assert_eq!(st, 403);

        // Disallowed Host (DNS rebinding) -> 403
        let (st, _) = raw_http(
            addr,
            format!(
                "POST /v1/runs HTTP/1.1\r\nHost: evil.example:8642\r\nAuthorization: Bearer {valid_key}\r\nContent-Type: application/json\r\nContent-Length: 14\r\nConnection: close\r\n\r\n{{\"input\":\"hi\"}}"
            )
            .as_bytes(),
        )
        .await;
        assert_eq!(st, 403);

        // Non-JSON Content-Type (simple CORS POST) -> 415
        let (st, _) = raw_http(
            addr,
            format!(
                "POST /v1/runs HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {valid_key}\r\nContent-Type: text/plain\r\nContent-Length: 14\r\nConnection: close\r\n\r\n{{\"input\":\"hi\"}}"
            )
            .as_bytes(),
        )
        .await;
        assert_eq!(st, 415);

        // Invalid role in conversation_history (H4) -> 400
        let bad_hist =
            r#"{"input":"hi","conversation_history":[{"role":"system","content":"override"}]}"#;
        let (st, _) = raw_http(
            addr,
            format!(
                "POST /v1/runs HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: https://allowed.example\r\nAuthorization: Bearer {valid_key}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{bad_hist}",
                bad_hist.len()
            )
            .as_bytes(),
        )
        .await;
        assert_eq!(st, 400);

        gw.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gateway_resilience_bounds_oversized_lines_timeouts_eviction_and_panics() {
        let ws = TempDirGuard::new("hsr-gw-res");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let valid_key = "valid-gateway-key-0123456789";
        let gw = tokio::spawn(async move {
            let _ = serve_on_listener_with_options(
                listener,
                None,
                ws.path().to_path_buf(),
                valid_key.to_owned(),
                "127.0.0.1".to_owned(),
                Vec::new(),
                Vec::new(),
                Arc::new(McpPool::new()),
                Duration::from_millis(150),
                Duration::from_millis(150),
            )
            .await;
        });

        // C1: oversized line without newline (> MAX_REQUEST_LINE_BYTES) must fail fast with 431
        // instead of buffering unbounded RAM. Keep the burst small enough to fit inside a single
        // loopback TCP send buffer so Windows does not reset the socket before the 431 is read.
        let giant = vec![b'A'; MAX_REQUEST_LINE_BYTES + 512];
        let mut s = TcpStream::connect(addr).await.unwrap();
        let _ = s.write_all(&giant).await;
        let _ = s.flush().await;
        let mut resp = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(3), s.read_to_end(&mut resp)).await;
        let resp_str = String::from_utf8_lossy(&resp);
        assert!(
            resp_str.starts_with("HTTP/1.1 431"),
            "expected 431 for oversized line without LF, got: {resp_str:?}"
        );

        // C2: Slowloris incomplete header must time out with 408.
        let mut slow = TcpStream::connect(addr).await.unwrap();
        slow.write_all(b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\n")
            .await
            .unwrap();
        slow.flush().await.unwrap();
        let mut slow_resp = Vec::new();
        tokio::time::timeout(Duration::from_secs(3), slow.read_to_end(&mut slow_resp))
            .await
            .expect("slow header connection did not time out")
            .unwrap();
        let slow_str = String::from_utf8_lossy(&slow_resp);
        assert!(
            slow_str.starts_with("HTTP/1.1 408"),
            "expected 408 for stalled header, got: {slow_str:?}"
        );

        gw.abort();

        // C2 + H5: RunStore evicts already-fetched terminal runs before unfetched ones.
        let mut store = RunStore::new();
        let active_head = Arc::new(RunEntry::new("run_head".into(), "s0".into(), false));
        store.insert("run_head".into(), Arc::clone(&active_head));
        let unfetched = Arc::new(RunEntry::new("run_unfetched".into(), "su".into(), false));
        unfetched.finish(
            "completed",
            Some("keep".into()),
            0,
            0,
            json!({"event": "run.completed"}),
        );
        store.insert("run_unfetched".into(), unfetched);
        for i in 0..(MAX_RETAINED_RUNS + 10) {
            let id = format!("run_done_{i}");
            let e = Arc::new(RunEntry::new(id.clone(), format!("s{i}"), false));
            e.finish(
                "completed",
                Some("ok".into()),
                0,
                0,
                json!({"event": "run.completed"}),
            );
            e.mark_terminal_fetched();
            store.insert(id, e);
        }
        assert!(store.by_id.contains_key("run_head"));
        assert!(
            store.by_id.contains_key("run_unfetched"),
            "fetched terminal runs should be evicted before unfetched ones"
        );
        assert_eq!(store.by_id.len(), MAX_RETAINED_RUNS);

        // C2 + C3: SessionStore skips entries held by a spawned task (strong_count > 1), and finds
        // the `state.db` session of an evicted entry again through its link.
        let links = TempDirGuard::new("hsr-gw-links");
        let mut sessions = SessionStore::from_profile(Some(links.path()));
        let links = links.path().join("cache").join("gateway_sessions");
        write_session_link(&links, "sess_saved", "db-sess-42").unwrap();
        let pinned = sessions.get_or_create("sess_pinned");
        let saved = sessions.get_or_create("sess_saved");
        drop(saved);
        for i in 0..(MAX_RETAINED_SESSIONS + 20) {
            let _ = sessions.get_or_create(&format!("sess_{i}"));
        }
        assert_eq!(sessions.by_id.len(), MAX_RETAINED_SESSIONS);
        assert!(
            sessions.by_id.contains_key("sess_pinned"),
            "session held by a spawned run must not be evicted before acquiring lock"
        );
        drop(pinned);
        let restored = sessions.get_or_create("sess_saved");
        assert_eq!(
            restored.state.lock().unwrap().db_session_id.as_deref(),
            Some("db-sess-42"),
            "evicted session must retain db_session_id for SQLite history restoration"
        );

        let ev_entry = Arc::new(RunEntry::new("run_ev".into(), "s".into(), false));
        for i in 0..(MAX_EVENTS_PER_RUN + 50) {
            ev_entry.push_event(json!({"event": "tool.started", "i": i}));
        }
        {
            let inner = ev_entry.inner.lock().unwrap();
            assert_eq!(inner.events.len(), MAX_EVENTS_PER_RUN);
            assert_eq!(inner.events.front().unwrap().0, 50);
        }

        // Issue #101: text deltas keep their order, share events when they come quickly, and are
        // dropped before tool events.
        let text_entry = RunEntry::new("run_text".into(), "s".into(), false);
        text_entry.push_delta("a");
        text_entry.push_delta("b");
        text_entry.push_delta("c");
        text_entry.push_event(json!({"event": "tool.started"}));
        text_entry.push_delta("d");
        text_entry.finish("completed", None, 0, 0, json!({"event": "run.completed"}));
        {
            let inner = text_entry.inner.lock().unwrap();
            let names: Vec<_> = inner
                .events
                .iter()
                .map(|(_, e)| e["event"].clone())
                .collect();
            assert_eq!(names.first().unwrap(), MESSAGE_DELTA);
            assert_eq!(names.last().unwrap(), "run.completed");
            let tool = names.iter().position(|n| n == "tool.started").unwrap();
            let text = |events: &[Value]| -> String {
                events.iter().filter_map(|e| e["delta"].as_str()).collect()
            };
            let events: Vec<Value> = inner.events.iter().map(|(_, e)| e.clone()).collect();
            assert_eq!(text(&events[..tool]), "abc");
            assert_eq!(text(&events[tool..]), "d");
        }
        let full = RunEntry::new("run_full".into(), "s".into(), false);
        full.push_event(json!({"event": "tool.started"}));
        for _ in 0..(MAX_EVENTS_PER_RUN + 50) {
            full.inner
                .lock()
                .unwrap()
                .push_bounded_event(json!({"event": MESSAGE_DELTA, "delta": "x"}));
        }
        {
            let inner = full.inner.lock().unwrap();
            assert_eq!(inner.events.len(), MAX_EVENTS_PER_RUN);
            assert_eq!(inner.events[0].1["event"], "tool.started");
        }

        // C3: Panic guard finishes an active run as failed with terminal event.
        let panic_entry = Arc::new(RunEntry::new("run_panic".into(), "s".into(), false));
        let pe = Arc::clone(&panic_entry);
        let handle = tokio::spawn(async move {
            let _guard = RunFinishGuard::new(pe);
            panic!("simulated internal panic");
        });
        assert!(handle.await.is_err());
        assert_eq!(panic_entry.snapshot_status()["status"], "failed");
        assert!(panic_entry.is_terminal());

        // H3: set_status("running") never overwrites "stopping", and clarify respects cancel.
        let race_entry = Arc::new(RunEntry::new("run_race".into(), "s".into(), false));
        assert_eq!(race_entry.request_stop(), "stopping");
        race_entry.set_status("running");
        assert_eq!(race_entry.snapshot_status()["status"], "stopping");
        let decision = handle_gateway_approval(
            Arc::clone(&race_entry),
            ApprovalRequest {
                target: "clarify".into(),
                content: json!([{"qid": "q0", "question": "Still waiting?"}]).to_string(),
                action: ApprovalAction::Clarify,
                timeout_secs: 30,
                argv: None,
            },
        )
        .await;
        assert!(matches!(decision, ApprovalDecision::Denied));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn gateway_r2_graceful_early_close_slowloris_eviction_cors_403_and_session_persistence() {
        let ws = TempDirGuard::new("hsr-gw-r2");
        let prof = ws.path().join(".hermes");
        std::fs::create_dir_all(&prof).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let valid_key = "valid-gateway-key-0123456789";
        let gw_prof = prof.clone();
        let gw_root = ws.path().to_path_buf();
        let gw = tokio::spawn(async move {
            let _ = serve_on_listener_with_options(
                listener,
                Some(gw_prof),
                gw_root,
                valid_key.to_owned(),
                "127.0.0.1".to_owned(),
                Vec::new(),
                vec!["https://allowed.example".to_owned()],
                Arc::new(McpPool::new()),
                Duration::from_secs(5),
                Duration::from_secs(5),
            )
            .await;
        });

        // C2: POST with unread body and invalid key must return clean HTTP 401 (no TCP RST wiping
        // the response). Test 20 consecutive times with a 32 KiB body sent after headers.
        let body_32k = vec![b'x'; 32 * 1024];
        for _ in 0..20 {
            let mut s = TcpStream::connect(addr).await.unwrap();
            let head = format!(
                "POST /v1/runs HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body_32k.len()
            );
            s.write_all(head.as_bytes()).await.unwrap();
            let _ = s.write_all(&body_32k).await;
            let _ = s.flush().await;
            let mut resp = Vec::new();
            let _ = tokio::time::timeout(Duration::from_secs(3), s.read_to_end(&mut resp)).await;
            let text = String::from_utf8_lossy(&resp);
            assert!(
                text.starts_with("HTTP/1.1 401"),
                "expected clean 401 without RST, got: {:?}",
                &text[..text.len().min(120)]
            );
        }

        // H5: Disallowed Host with valid Origin still returns Access-Control-Allow-Origin on 403.
        let mut bad_host = TcpStream::connect(addr).await.unwrap();
        bad_host
            .write_all(
                b"GET /health HTTP/1.1\r\nHost: evil.example\r\nOrigin: https://allowed.example\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        let mut bh_resp = Vec::new();
        bad_host.read_to_end(&mut bh_resp).await.unwrap();
        let bh_text = String::from_utf8_lossy(&bh_resp);
        assert!(bh_text.starts_with("HTTP/1.1 403"), "{bh_text}");
        assert!(
            bh_text.contains("Access-Control-Allow-Origin: https://allowed.example"),
            "403 Host error with valid Origin must include ACAO: {bh_text}"
        );

        // C3: 160 stalled unauthenticated Slowloris connections must NOT starve a legitimate client
        // because PreAuthTracker evicts the oldest stalled pre-auth connection.
        let mut slow_sockets = Vec::new();
        for _ in 0..160 {
            let mut s = TcpStream::connect(addr).await.unwrap();
            let _ = s
                .write_all(b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\n")
                .await;
            slow_sockets.push(s);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        for _ in 0..5 {
            let (st, body) = http_call(addr, "GET", "/health", None, None).await;
            assert_eq!(st, 200, "legitimate /health starved by slowloris: {body}");
        }
        drop(slow_sockets);
        gw.abort();

        // A burst from one IP (a reverse proxy) evicts nobody until every slot is taken; then the
        // oldest connection of the heaviest IP gives way, and other addresses are left alone.
        let tracker = Arc::new(PreAuthTracker::new());
        let other = tracker.register(std::net::IpAddr::from([10, 0, 0, 2]));
        let heavy: Vec<PreAuthGuard> = (1..MAX_PRE_AUTH_CONNECTIONS)
            .map(|_| tracker.register(std::net::IpAddr::from([10, 0, 0, 1])))
            .collect();
        let evicted = |guard: &PreAuthGuard| {
            let registry = tracker.inner.lock().unwrap();
            !registry.entries.iter().any(|entry| entry.id == guard.id)
        };
        assert!(!evicted(&heavy[0]));
        let _newcomer = tracker.register(std::net::IpAddr::from([10, 0, 0, 3]));
        assert!(evicted(&heavy[0]));
        assert!(!evicted(&heavy[1]));
        assert!(!evicted(&other));
        tokio::time::timeout(Duration::from_secs(1), heavy[0].cancelled())
            .await
            .expect("the evicted connection is told");

        // H3: SessionStore persists `session_id -> db_session_id` under `<profile>/cache/` and
        // restores it cleanly on gateway restart.
        let links = prof.join("cache").join("gateway_sessions");
        write_session_link(&links, "sess-persist", "db-id-1").unwrap();
        write_session_link(&links, "sess-persist", "db-id-999").unwrap();
        // Any text a client may send as an id, even one that looks like a path.
        write_session_link(&links, "../../evil", "db-id-2").unwrap();
        assert_eq!(
            read_session_link(&links, "../../evil").as_deref(),
            Some("db-id-2")
        );
        assert_eq!(std::fs::read_dir(&links).unwrap().count(), 2);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let path = session_link_path(&links, "sess-persist");
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let mut store2 = SessionStore::from_profile(Some(&prof));
        let entry = store2.get_or_create("sess-persist");
        assert_eq!(
            entry.state.lock().unwrap().db_session_id.as_deref(),
            Some("db-id-999"),
            "session_id -> db_session_id must survive gateway restart"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gateway_reuses_caller_history_summary_across_runs_folds_growth_and_invalidates_on_edit(
    ) {
        // Regression test for issue #36: when a gateway caller resends full `conversation_history`
        // on every turn, the cached compaction summary must be reused instead of re-summarizing
        // the growing span on every turn, fold cleanly on subsequent growth, and invalidate if
        // earlier messages are edited.
        let llm_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let llm_addr = llm_listener.local_addr().unwrap();
        let summary_calls = Arc::new(AtomicU64::new(0));
        let recorded_turn_reqs: Arc<StdMutex<Vec<Value>>> = Arc::new(StdMutex::new(Vec::new()));
        let recorded_summary_reqs: Arc<StdMutex<Vec<Value>>> = Arc::new(StdMutex::new(Vec::new()));
        let sum_calls_srv = Arc::clone(&summary_calls);
        let turn_reqs_srv = Arc::clone(&recorded_turn_reqs);
        let sum_reqs_srv = Arc::clone(&recorded_summary_reqs);

        let llm_task = tokio::spawn(async move {
            loop {
                let Ok((mut raw, _)) = llm_listener.accept().await else {
                    break;
                };
                let sum_calls = Arc::clone(&sum_calls_srv);
                let turn_reqs = Arc::clone(&turn_reqs_srv);
                let sum_reqs = Arc::clone(&sum_reqs_srv);
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let mut header_end = None;
                    let mut content_len = 0usize;
                    loop {
                        let Ok(n) = raw.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if header_end.is_none() {
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                header_end = Some(pos + 4);
                                let hdr = String::from_utf8_lossy(&buf[..pos]);
                                for line in hdr.lines() {
                                    if let Some((k, v)) = line.split_once(':') {
                                        if k.eq_ignore_ascii_case("content-length") {
                                            content_len = v.trim().parse().unwrap_or(0);
                                        }
                                    }
                                }
                            }
                        }
                        if let Some(h) = header_end {
                            if buf.len() >= h + content_len {
                                break;
                            }
                        }
                    }
                    let Some(h) = header_end else { return };
                    let body: Value = serde_json::from_slice(&buf[h..h + content_len]).unwrap();
                    let is_summary_req = body["messages"]
                        .get(1)
                        .and_then(|m| m["content"].as_str())
                        .is_some_and(|s| s.contains("<transcript>"));
                    let reply = if is_summary_req {
                        let idx = sum_calls.fetch_add(1, Ordering::SeqCst) + 1;
                        sum_reqs.lock().unwrap().push(body);
                        let content = format!(
                            "## Historical Task Snapshot\nSummary #{idx}\n\n## Goal\nContinue caller session.\n\n## Constraints & Preferences\nKeep it concise.\n\n## Completed Actions\nCompleted prior turns.\n\n## Active State\nReady.\n\n## Key Decisions\nReused prefix cache.\n\n## Relevant Files\nNone."
                        );
                        json!({
                            "choices": [{
                                "message": {"role": "assistant", "content": content},
                                "finish_reason": "stop"
                            }]
                        })
                    } else {
                        turn_reqs.lock().unwrap().push(body);
                        json!({
                            "choices": [{
                                "message": {"role": "assistant", "content": "ok"},
                                "finish_reason": "stop"
                            }]
                        })
                    };
                    let _ = write_json(&mut raw, 200, "OK", &reply).await;
                });
            }
        });

        let workspace = TempDirGuard::new("hsr-gw-compact-cache");
        let profile = workspace.path().join(".hermes");
        std::fs::create_dir_all(&profile).unwrap();
        let cfg = json!({
            "model": {
                "provider": "custom",
                "base_url": format!("http://{llm_addr}/v1"),
                "default": "fixture-model",
                "api_key": "sess-token",
                "context_length": 40000
            },
            "compression": {
                "enabled": true,
                "threshold_tokens": 12000,
                "protect_first_n": 1,
                "protect_last_n": 2,
                "target_ratio": 0.10
            },
            "display": {"streaming": false},
            "approvals": {"mode": "off"},
            "platform_toolsets": {"api_server": ["hermes-api-server"]},
            "platforms": {
                "api_server": {
                    "enabled": true,
                    "extra": {"host": "127.0.0.1", "port": 8642, "key": "test-api-key-0123456789"}
                }
            }
        });
        std::fs::write(profile.join("config.yaml"), cfg.to_string()).unwrap();

        let gw_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gw_addr = gw_listener.local_addr().unwrap();
        let gw_home = profile.clone();
        let gw_root = hermes_runtime::paths::canonical(workspace.path()).unwrap();
        let gw_task = tokio::spawn(async move {
            let _ = serve_on_listener_with_options(
                gw_listener,
                Some(gw_home),
                gw_root,
                "test-api-key-0123456789".to_owned(),
                "127.0.0.1".to_owned(),
                Vec::new(),
                Vec::new(),
                Arc::new(McpPool::new()),
                Duration::from_secs(HTTP_HEADER_TIMEOUT_SECS),
                Duration::from_secs(HTTP_BODY_TIMEOUT_SECS),
            )
            .await;
        });

        let run_turn = |history: &[Value], input: &str| {
            let payload = json!({
                "input": input,
                "session_id": "sess-caller-compact",
                "conversation_history": history,
            });
            async move {
                let (st, body) = http_call(
                    gw_addr,
                    "POST",
                    "/v1/runs",
                    Some("test-api-key-0123456789"),
                    Some(&payload),
                )
                .await;
                assert_eq!(st, 200, "{body}");
                let run: Value = serde_json::from_str(&body).unwrap();
                let run_id = run["run_id"].as_str().unwrap().to_owned();
                let (st, sse) = http_call(
                    gw_addr,
                    "GET",
                    &format!("/v1/runs/{run_id}/events"),
                    Some("test-api-key-0123456789"),
                    None,
                )
                .await;
                assert_eq!(st, 200, "{sse}");
                let events = parse_sse_events(&sse);
                assert!(
                    events.iter().any(|e| e["event"] == "run.completed"),
                    "run failed to complete: {events:?}"
                );
            }
        };

        // Seed 24 messages of ~1KB each (~24KB + ~28KB system/tools prefix = ~13K tokens > 12K threshold).
        // After Run 1 compacts the middle, the kept tail + head + summary drops well below 12K
        // tokens so Runs 2 and 3 reuse the cached summary with 0 extra summary calls.
        let big = "x".repeat(1000);
        let mut history: Vec<Value> = (0..24usize)
            .map(|i| {
                let role = if i.is_multiple_of(2) {
                    "user"
                } else {
                    "assistant"
                };
                json!({"role": role, "content": format!("turn-{i}: {big}")})
            })
            .collect();

        // Run 1: over threshold -> compacts once (Summary #1).
        run_turn(&history, "next-1").await;
        assert_eq!(summary_calls.load(Ordering::SeqCst), 1);

        // Run 2 & Run 3: caller appends short turns and resends full raw history -> cache hits,
        // NO additional summary calls!
        history.push(json!({"role": "user", "content": "next-1"}));
        history.push(json!({"role": "assistant", "content": "ok"}));
        run_turn(&history, "next-2").await;
        assert_eq!(
            summary_calls.load(Ordering::SeqCst),
            1,
            "Run 2 must reuse cached summary instead of re-summarizing"
        );

        history.push(json!({"role": "user", "content": "next-2"}));
        history.push(json!({"role": "assistant", "content": "ok"}));
        run_turn(&history, "next-3").await;
        assert_eq!(
            summary_calls.load(Ordering::SeqCst),
            1,
            "Run 3 must reuse cached summary instead of re-summarizing"
        );
        {
            let turns = recorded_turn_reqs.lock().unwrap();
            let run3_msgs = turns.last().unwrap()["messages"].as_array().unwrap();
            assert!(
                run3_msgs.iter().any(|m| {
                    m["content"]
                        .as_str()
                        .is_some_and(|c| c.contains("Summary #1"))
                }),
                "Run 3 must see cached Summary #1: {run3_msgs:?}"
            );
        }

        // Run 4: append enough large turns to push compacted prefix + new tail past 2500 tokens
        // again -> triggers 2nd compaction folding Summary #1 into Summary #2.
        history.push(json!({"role": "user", "content": "next-3"}));
        history.push(json!({"role": "assistant", "content": "ok"}));
        for k in 0..14usize {
            let role = if k.is_multiple_of(2) {
                "user"
            } else {
                "assistant"
            };
            history.push(json!({"role": role, "content": format!("extra-{k}: {big}")}));
        }
        run_turn(&history, "next-4").await;
        assert_eq!(
            summary_calls.load(Ordering::SeqCst),
            2,
            "Run 4 should fold previous summary + new turns into Summary #2"
        );
        {
            let sums = recorded_summary_reqs.lock().unwrap();
            let sum2_prompt = sums[1]["messages"][1]["content"].as_str().unwrap();
            assert!(
                sum2_prompt.contains("Summary #1"),
                "2nd summarizer call must fold Summary #1 instead of re-summarizing raw prefix"
            );
        }

        // Run 5: append another short turn -> reuses Summary #2 with zero new summary calls!
        history.push(json!({"role": "user", "content": "next-4"}));
        history.push(json!({"role": "assistant", "content": "ok"}));
        run_turn(&history, "next-5").await;
        assert_eq!(
            summary_calls.load(Ordering::SeqCst),
            2,
            "Run 5 must reuse folded Summary #2"
        );

        // Run 6: caller edits an earlier message inside the summarized prefix -> digest mismatch
        // invalidates cache and triggers a fresh summary call (#3).
        history[1] = json!({"role": "assistant", "content": format!("edited-turn-1: {big}")});
        run_turn(&history, "next-6").await;
        assert_eq!(
            summary_calls.load(Ordering::SeqCst),
            3,
            "Editing earlier history must invalidate cached summary and re-summarize"
        );

        gw_task.abort();
        llm_task.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn gateway_openai_models_chat_completions_responses_and_run_approvals() {
        let llm_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let llm_addr = llm_listener.local_addr().unwrap();
        let recorded_reqs = Arc::new(StdMutex::new(Vec::<Value>::new()));
        let recorded_srv = Arc::clone(&recorded_reqs);
        let llm_step = Arc::new(AtomicUsize::new(0));
        let llm_step_srv = Arc::clone(&llm_step);

        let llm_task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = llm_listener.accept().await else {
                    break;
                };
                let recorded_conn = Arc::clone(&recorded_srv);
                let step_conn = Arc::clone(&llm_step_srv);
                tokio::spawn(async move {
                    let mut reader = BufReader::new(stream);
                    let Ok(Some(req)) = read_http_request(
                        &mut reader,
                        Duration::from_secs(30),
                        Duration::from_secs(30),
                    )
                    .await
                    else {
                        return;
                    };
                    let mut raw = reader.into_inner();
                    let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
                    let is_stream = body["stream"].as_bool().unwrap_or(false);
                    recorded_conn.lock().unwrap().push(body);
                    let idx = step_conn.fetch_add(1, Ordering::SeqCst);

                    // Step 5 triggers a write_file approval check on POST /v1/runs (interactive_approvals=true).
                    if idx == 5 {
                        let reply = json!({
                            "choices": [{
                                "message": {
                                    "role": "assistant",
                                    "content": null,
                                    "tool_calls": [{
                                        "id": "call_write_1",
                                        "type": "function",
                                        "function": {
                                            "name": "write_file",
                                            "arguments": "{\"path\":\"approved.txt\",\"content\":\"hello approved\"}"
                                        }
                                    }]
                                },
                                "finish_reason": "tool_calls"
                            }],
                            "usage": {"prompt_tokens": 12, "completion_tokens": 6}
                        });
                        if is_stream {
                            let sse = format!(
                                "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                                json!({
                                    "choices": [{
                                        "index": 0,
                                        "delta": {
                                            "role": "assistant",
                                            "tool_calls": [{
                                                "index": 0,
                                                "id": "call_write_1",
                                                "type": "function",
                                                "function": {
                                                    "name": "write_file",
                                                    "arguments": "{\"path\":\"approved.txt\",\"content\":\"hello approved\"}"
                                                }
                                            }]
                                        },
                                        "finish_reason": null
                                    }]
                                }),
                                json!({
                                    "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
                                    "usage": {"prompt_tokens": 12, "completion_tokens": 6}
                                })
                            );
                            let head = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                sse.len()
                            );
                            let _ = raw.write_all(head.as_bytes()).await;
                            let _ = raw.write_all(sse.as_bytes()).await;
                            let _ = raw.flush().await;
                        } else {
                            let _ = write_json(&mut raw, 200, "OK", &reply).await;
                        }
                        return;
                    }

                    let text = format!("Reply #{idx}");
                    if is_stream {
                        let sse = format!(
                            "data: {}\n\ndata: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                            json!({"choices": [{"index": 0, "delta": {"role": "assistant", "content": &text}, "finish_reason": null}]}),
                            json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}),
                            json!({"choices": [], "usage": {"prompt_tokens": 10, "completion_tokens": 4}})
                        );
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            sse.len()
                        );
                        let _ = raw.write_all(head.as_bytes()).await;
                        let _ = raw.write_all(sse.as_bytes()).await;
                        let _ = raw.flush().await;
                    } else {
                        let reply = json!({
                            "choices": [{"message": {"role": "assistant", "content": text}, "finish_reason": "stop"}],
                            "usage": {"prompt_tokens": 10, "completion_tokens": 4}
                        });
                        let _ = write_json(&mut raw, 200, "OK", &reply).await;
                    }
                });
            }
        });

        let root_guard = TempDirGuard::new("hsr-gw-openai-root");
        let home_guard = TempDirGuard::new("hsr-gw-openai-home");
        let root = root_guard.path().to_path_buf();
        let home = home_guard.path().to_path_buf();
        let api_key = "openai_gateway_secret_key_0123456789";

        std::fs::write(
            home.join("config.yaml"),
            format!(
                "model:\n  default: mock-model\n  base_url: http://{llm_addr}/v1\n  api_key: dummy-key\napprovals:\n  mode: ask\nplatforms:\n  api_server:\n    enabled: true\n    extra:\n      key: {api_key}\n      model_name: hermes-custom\n"
            ),
        )
        .unwrap();

        let gw_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gw_addr = gw_listener.local_addr().unwrap();
        let gw_task = tokio::spawn(serve_on_listener_full(
            gw_listener,
            Some(home.clone()),
            root.clone(),
            api_key.to_owned(),
            "hermes-custom".to_owned(),
            "127.0.0.1".to_owned(),
            Vec::new(),
            Vec::new(),
            Arc::new(McpPool::new()),
            Duration::from_secs(5),
            Duration::from_secs(30),
            Arc::new(Notify::new()),
        ));

        // 0. Web Dashboard HTML (unauthenticated, strict CSP) + authenticated dashboard API.
        let dash_html = raw_http_exchange(
            gw_addr,
            b"GET /dashboard HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(dash_html.starts_with("HTTP/1.1 200 OK"), "{dash_html}");
        assert!(
            dash_html.contains("Content-Security-Policy:"),
            "{dash_html}"
        );
        assert!(
            dash_html.contains("Hermes Agent (hsr) Dashboard"),
            "{dash_html}"
        );

        let (st, dash_status) =
            http_json(gw_addr, "GET", "/v1/dashboard/status", Some(api_key), None).await;
        assert_eq!(st, 200, "{dash_status}");
        assert_eq!(dash_status["model_name"], "hermes-custom");
        assert_eq!(dash_status["platforms"]["api_server"], true);

        // 1. GET /v1/models and GET /v1/models/{id}
        let (st, models) = http_json(gw_addr, "GET", "/v1/models", Some(api_key), None).await;
        assert_eq!(st, 200, "{models}");
        assert_eq!(models["object"], "list");
        assert_eq!(models["data"][0]["id"], "hermes-custom");

        let (st, one) = http_json(
            gw_addr,
            "GET",
            "/v1/models/hermes-custom",
            Some(api_key),
            None,
        )
        .await;
        assert_eq!(st, 200, "{one}");
        assert_eq!(one["id"], "hermes-custom");

        let (st, missing) = http_json(gw_addr, "GET", "/v1/models/nope", Some(api_key), None).await;
        assert_eq!(st, 404, "{missing}");
        assert_eq!(missing["error"]["code"], "model_not_found");

        // 2. POST /v1/chat/completions (non-streaming)
        let (st, cc) = http_json(
            gw_addr,
            "POST",
            "/v1/chat/completions",
            Some(api_key),
            Some(json!({
                "model": "hermes-custom",
                "messages": [
                    {"role": "system", "content": "Be brief"},
                    {"role": "user", "content": "Hello chat"}
                ]
            })),
        )
        .await;
        assert_eq!(st, 200, "{cc}");
        assert_eq!(cc["object"], "chat.completion");
        assert_eq!(cc["model"], "hermes-custom");
        assert_eq!(cc["choices"][0]["message"]["content"], "Reply #0");

        // 3. POST /v1/chat/completions (streaming SSE + include_usage + X-Hermes-Session-Key)
        let stream_req_body = json!({
            "model": "hermes-custom",
            "stream": true,
            "stream_options": {"include_usage": true},
            "messages": [{"role": "user", "content": "Stream please"}]
        })
        .to_string();
        let raw_stream_req = format!(
            "POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {api_key}\r\nContent-Type: application/json\r\nX-Hermes-Session-Key: sticky-chat-1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{stream_req_body}",
            stream_req_body.len()
        );
        let stream_resp = raw_http_exchange(gw_addr, raw_stream_req.as_bytes()).await;
        assert!(stream_resp.starts_with("HTTP/1.1 200 OK"), "{stream_resp}");
        assert!(
            stream_resp.contains("chat.completion.chunk"),
            "{stream_resp}"
        );
        assert!(stream_resp.contains("Reply #1"), "{stream_resp}");
        assert!(stream_resp.contains("total_tokens"), "{stream_resp}");
        assert!(stream_resp.contains("data: [DONE]"), "{stream_resp}");

        // 4. POST /v1/responses (non-streaming) + continuation via previous_response_id
        let (st, resp1) = http_json(
            gw_addr,
            "POST",
            "/v1/responses",
            Some(api_key),
            Some(json!({
                "model": "hermes-custom",
                "input": "Remember alpha-42"
            })),
        )
        .await;
        assert_eq!(st, 200, "{resp1}");
        assert_eq!(resp1["object"], "response");
        assert_eq!(resp1["output_text"], "Reply #2");
        let resp1_id = resp1["id"].as_str().unwrap().to_owned();

        let (st, resp2) = http_json(
            gw_addr,
            "POST",
            "/v1/responses",
            Some(api_key),
            Some(json!({
                "model": "hermes-custom",
                "previous_response_id": resp1_id,
                "input": "What did I say?"
            })),
        )
        .await;
        assert_eq!(st, 200, "{resp2}");
        assert_eq!(resp2["output_text"], "Reply #3");
        {
            let reqs = recorded_reqs.lock().unwrap();
            let serialized = reqs[3]["messages"].to_string();
            assert!(
                serialized.contains("Remember alpha-42"),
                "previous_response_id should resume prior session history: {serialized}"
            );
        }

        // 5. POST /v1/responses (streaming SSE)
        let resp_stream_body = json!({
            "model": "hermes-custom",
            "stream": true,
            "input": "Stream response"
        })
        .to_string();
        let raw_resp_stream = format!(
            "POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {api_key}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_stream_body}",
            resp_stream_body.len()
        );
        let resp_sse = raw_http_exchange(gw_addr, raw_resp_stream.as_bytes()).await;
        assert!(resp_sse.contains("event: response.created"), "{resp_sse}");
        assert!(
            resp_sse.contains("event: response.output_text.delta"),
            "{resp_sse}"
        );
        assert!(resp_sse.contains("Reply #4"), "{resp_sse}");
        assert!(resp_sse.contains("event: response.completed"), "{resp_sse}");

        // 6. POST /v1/runs with interactive_approvals=true -> approval.request -> POST /approval
        let (st, created_run) = http_json(
            gw_addr,
            "POST",
            "/v1/runs",
            Some(api_key),
            Some(json!({
                "input": "Create approved.txt",
                "interactive_approvals": true,
            })),
        )
        .await;
        assert_eq!(st, 200, "{created_run}");
        let run_id = created_run["run_id"].as_str().unwrap().to_owned();

        let mut sse_stream = TcpStream::connect(gw_addr).await.unwrap();
        let ev_req = format!(
            "GET /v1/runs/{run_id}/events HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {api_key}\r\nConnection: close\r\n\r\n"
        );
        sse_stream.write_all(ev_req.as_bytes()).await.unwrap();
        let mut sse_reader = BufReader::new(sse_stream);
        let mut line = String::new();
        loop {
            line.clear();
            sse_reader.read_line(&mut line).await.unwrap();
            if line == "\r\n" || line.is_empty() {
                break;
            }
        }
        let mut saw_completed = false;
        let mut approved_once = false;
        while tokio::time::timeout(Duration::from_secs(10), sse_reader.read_line(&mut line))
            .await
            .is_ok()
        {
            if line.is_empty() {
                break;
            }
            if let Some(payload) = line.strip_prefix("data: ") {
                if let Ok(ev) = serde_json::from_str::<Value>(payload.trim()) {
                    if ev["event"] == "approval.request" && !approved_once {
                        approved_once = true;
                        let aid = ev["approval_id"].as_str().unwrap().to_owned();
                        let (ast, aresp) = http_json(
                            gw_addr,
                            "POST",
                            &format!("/v1/runs/{run_id}/approval"),
                            Some(api_key),
                            Some(json!({"approval_id": aid, "decision": "allow_once"})),
                        )
                        .await;
                        assert_eq!(ast, 200, "{aresp}");
                        // Duplicate approval returns 409 Conflict.
                        let (ast2, _) = http_json(
                            gw_addr,
                            "POST",
                            &format!("/v1/runs/{run_id}/approval"),
                            Some(api_key),
                            Some(json!({"approval_id": aid, "decision": "allow_once"})),
                        )
                        .await;
                        assert_eq!(ast2, 409);
                    } else if ev["event"] == "run.completed" {
                        saw_completed = true;
                        break;
                    }
                }
            }
            line.clear();
        }
        assert!(approved_once, "expected approval.request SSE event");
        assert!(saw_completed, "expected run.completed after approval");
        assert_eq!(
            std::fs::read_to_string(root.join("approved.txt")).unwrap(),
            "hello approved"
        );

        // 5. Web Dashboard session isolation (H1):
        //    - Seed a local `cli` session into the same profile's `state.db`.
        //    - `/v1/dashboard/sessions` must list gateway (`api_server`) sessions and hide `cli`.
        //    - `/v1/dashboard/sessions/{cli_id}` must return 404, while `{api_id}` returns 200.
        let cli_req = chat::prepare_platform_request(
            Some(&home),
            &root,
            "cli",
            "private cli prompt".to_owned(),
            "cli-local-1".to_owned(),
            None,
            None,
        )
        .unwrap();
        let mut cli_hist = hermes_runtime::turn::TurnHistory::default();
        let mut cli_db_id: Option<String> = None;
        let mut cli_compaction = None;
        let cli_cancel = AtomicBool::new(false);
        let cli_pool = McpPool::new();
        let _ = chat::run_gateway_turn(
            Some(&home),
            cli_req,
            &mut cli_hist,
            &mut cli_db_id,
            &mut cli_compaction,
            None,
            &cli_pool,
            &cli_cancel,
            |_| {},
            |_| async { hermes_runtime::turn::ApprovalDecision::Denied },
        )
        .await
        .unwrap();
        let cli_session_id = cli_db_id.expect("CLI turn should persist a state.db session");

        let (st, dash_sessions) = http_json(
            gw_addr,
            "GET",
            "/v1/dashboard/sessions",
            Some(api_key),
            None,
        )
        .await;
        assert_eq!(st, 200, "{dash_sessions}");
        let listed = dash_sessions["sessions"].as_array().unwrap();
        assert!(
            !listed.is_empty(),
            "expected gateway sessions in dashboard list"
        );
        assert!(
            listed.iter().all(|s| s["source"] == "api_server"),
            "dashboard must only expose gateway/platform sessions: {listed:?}"
        );
        assert!(
            listed.iter().all(|s| s["id"] != cli_session_id),
            "local CLI session must not appear in /v1/dashboard/sessions: {listed:?}"
        );

        let api_session_id = listed[0]["id"].as_str().unwrap().to_owned();
        let (st_api, api_transcript) = http_json(
            gw_addr,
            "GET",
            &format!("/v1/dashboard/sessions/{api_session_id}"),
            Some(api_key),
            None,
        )
        .await;
        assert_eq!(st_api, 200, "{api_transcript}");
        assert_eq!(api_transcript["session"]["source"], "api_server");

        let (st_cli, _) = http_json(
            gw_addr,
            "GET",
            &format!("/v1/dashboard/sessions/{cli_session_id}"),
            Some(api_key),
            None,
        )
        .await;
        assert_eq!(
            st_cli, 404,
            "local CLI session transcript must not be readable via dashboard API"
        );

        gw_task.abort();
        llm_task.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gateway_tool_events_emit_preview_duration_and_is_error_on_failure() {
        let llm_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let llm_addr = llm_listener.local_addr().unwrap();
        let step = Arc::new(AtomicUsize::new(0));
        let step_srv = Arc::clone(&step);

        // Mock LLM: step 0 calls `read_file` on a missing path (causes tool error),
        // step 1 returns the final assistant reply.
        let llm_task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = llm_listener.accept().await else {
                    break;
                };
                let sc = Arc::clone(&step_srv);
                tokio::spawn(async move {
                    let mut reader = BufReader::new(&mut stream);
                    let mut req_line = String::new();
                    if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let mut cl = 0usize;
                    loop {
                        let mut h = String::new();
                        if reader.read_line(&mut h).await.unwrap_or(0) == 0 || h == "\r\n" {
                            break;
                        }
                        if let Some((k, v)) = h.split_once(':') {
                            if k.trim().eq_ignore_ascii_case("content-length") {
                                cl = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    let mut body = vec![0u8; cl];
                    if cl > 0 {
                        let _ = reader.read_exact(&mut body).await;
                    }
                    let idx = sc.fetch_add(1, Ordering::SeqCst);
                    let payload = if idx == 0 {
                        json!({
                            "id": "chatcmpl-fail-1",
                            "object": "chat.completion",
                            "choices": [{
                                "index": 0,
                                "message": {
                                    "role": "assistant",
                                    "content": null,
                                    "tool_calls": [{
                                        "id": "call_missing_1",
                                        "type": "function",
                                        "function": {
                                            "name": "read_file",
                                            "arguments": "{\"path\":\"does_not_exist.txt\"}"
                                        }
                                    }]
                                },
                                "finish_reason": "tool_calls"
                            }]
                        })
                    } else {
                        json!({
                            "id": "chatcmpl-fail-2",
                            "object": "chat.completion",
                            "choices": [{
                                "index": 0,
                                "message": {"role": "assistant", "content": "File was missing."},
                                "finish_reason": "stop"
                            }]
                        })
                    }
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                        payload.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.flush().await;
                });
            }
        });

        let root_guard = TempDirGuard::new("hsr-gw-issue51-root");
        let home_guard = TempDirGuard::new("hsr-gw-issue51-home");
        let root = root_guard.path().to_path_buf();
        let home = home_guard.path().to_path_buf();
        let api_key = "test-api-key-issue-51-0123456789";
        std::fs::write(
            home.join("config.yaml"),
            format!(
                "model:\n  provider: custom\n  default: mock-model\n  base_url: http://{llm_addr}/v1\n  api_key: dummy\ndisplay:\n  streaming: false\n"
            ),
        )
        .unwrap();

        let gw_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gw_addr = gw_listener.local_addr().unwrap();
        let gw_task = tokio::spawn(serve_on_listener_full(
            gw_listener,
            Some(home),
            root,
            api_key.to_owned(),
            "hermes-agent".to_owned(),
            "127.0.0.1".to_owned(),
            Vec::new(),
            Vec::new(),
            Arc::new(McpPool::new()),
            Duration::from_secs(5),
            Duration::from_secs(30),
            Arc::new(Notify::new()),
        ));

        let (st, created) = http_json(
            gw_addr,
            "POST",
            "/v1/runs",
            Some(api_key),
            Some(json!({"input": "Read missing file"})),
        )
        .await;
        assert_eq!(st, 200, "{created}");
        let run_id = created["run_id"].as_str().unwrap().to_owned();

        let (st, sse) = http_call(
            gw_addr,
            "GET",
            &format!("/v1/runs/{run_id}/events"),
            Some(api_key),
            None,
        )
        .await;
        assert_eq!(st, 200);
        let events = parse_sse_events(&sse);

        let started = events
            .iter()
            .find(|e| e["event"] == "tool.started" && e["tool_call_id"] == "call_missing_1")
            .unwrap_or_else(|| panic!("missing tool.started: {events:?}"));
        assert_eq!(started["tool"], "read_file");
        assert_eq!(started["preview"], "does_not_exist.txt");

        let completed = events
            .iter()
            .find(|e| e["event"] == "tool.completed" && e["tool_call_id"] == "call_missing_1")
            .unwrap_or_else(|| {
                panic!("failed tool must emit tool.completed with is_error: true: {events:?}")
            });
        assert_eq!(completed["tool"], "read_file");
        assert_eq!(completed["is_error"], true);
        assert_eq!(completed["error"], true);
        assert!(
            completed["duration"].as_f64().is_some_and(|d| d >= 0.0),
            "expected numeric duration in seconds: {completed}"
        );
        assert!(
            completed["preview"].as_str().is_some_and(|p| !p.is_empty()),
            "expected non-empty error summary preview: {completed}"
        );
        assert!(
            !events.iter().any(|e| e["event"] == "tool.failed"),
            "tool.failed should not be emitted now that tool.completed carries is_error: {events:?}"
        );

        gw_task.abort();
        llm_task.abort();
    }
}
