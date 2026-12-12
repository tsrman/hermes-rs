//! `hsr acp`: Agent Client Protocol (ACP) JSON-RPC 2.0 server over stdio.
//!
//! Enables editors supporting ACP (Zed, JetBrains, VS Code, Neovim) to spawn `hsr acp` as a local
//! coding agent with streaming text/thought/tool updates and interactive `session/request_permission`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clap::Args;
use hermes_runtime::mcp::McpPool;
use hermes_runtime::turn::{
    ApprovalAction, ApprovalDecision, ApprovalRequest, CallerCompaction, TurnEvent, TurnHistory,
};
use serde_json::{json, Value};
#[cfg(test)]
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot, Mutex as AsyncMutex};

use crate::chat::{self, GatewayTurnStatus};

const MAX_ACP_LINE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Args, Default)]
pub struct AcpArgs {
    /// Default working directory when the client does not specify `cwd` in `session/new`.
    #[arg(long)]
    pub cwd: Option<PathBuf>,
    /// Auto-approve non-hardline actions without sending `session/request_permission`.
    #[arg(long)]
    pub yolo: bool,
}

pub async fn run(home: Option<&Path>, args: AcpArgs) -> Result<u8, String> {
    let default_root = match args.cwd {
        Some(dir) => dir,
        None => std::env::current_dir().map_err(|e| format!("failed reading cwd: {e}"))?,
    };
    let (in_tx, in_rx) = mpsc::unbounded_channel::<String>();
    std::thread::spawn(move || {
        use std::io::BufRead;
        let stdin = std::io::stdin();
        let mut handle = stdin.lock();
        let mut buf = String::new();
        loop {
            buf.clear();
            match handle.read_line(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if in_tx.send(buf.clone()).is_err() {
                        break;
                    }
                }
            }
        }
    });
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
    let writer_thread = std::thread::spawn(move || {
        use std::io::Write;
        let stdout = std::io::stdout();
        let mut handle = stdout.lock();
        while let Some(line) = out_rx.blocking_recv() {
            if writeln!(handle, "{line}").is_err() || handle.flush().is_err() {
                break;
            }
        }
    });

    let res = serve_acp_channels(
        home.map(Path::to_path_buf),
        default_root,
        args.yolo,
        in_rx,
        out_tx,
    )
    .await;
    let _ = writer_thread.join();
    res?;
    Ok(0)
}

struct AcpSession {
    cwd: PathBuf,
    lock: AsyncMutex<()>,
    state: StdMutex<AcpSessionState>,
    active_cancel: StdMutex<Option<Arc<AtomicBool>>>,
}

#[derive(Default)]
struct AcpSessionState {
    history: TurnHistory,
    db_session_id: Option<String>,
    caller_compaction: Option<CallerCompaction>,
}

#[derive(Clone)]
struct AcpContext {
    home: Option<PathBuf>,
    default_root: PathBuf,
    yolo: bool,
    mcp_pool: Arc<McpPool>,
    out_tx: mpsc::UnboundedSender<String>,
    sessions: Arc<StdMutex<HashMap<String, Arc<AcpSession>>>>,
    pending_client_reqs: Arc<StdMutex<HashMap<u64, oneshot::Sender<Value>>>>,
    next_server_id: Arc<AtomicU64>,
    session_seq: Arc<AtomicU64>,
}

impl AcpContext {
    fn send_json(&self, value: &Value) {
        if let Ok(line) = serde_json::to_string(value) {
            let _ = self.out_tx.send(line);
        }
    }

    fn send_result(&self, id: Value, result: Value) {
        self.send_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        }));
    }

    fn send_error(&self, id: Value, code: i64, message: impl Into<String>) {
        self.send_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": code,
                "message": message.into(),
            }
        }));
    }

    fn send_session_update(&self, session_id: &str, update: Value) {
        self.send_json(&json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": session_id,
                "update": update,
            }
        }));
    }

    async fn request_client(
        &self,
        method: &str,
        params: Value,
        timeout_secs: u64,
    ) -> Option<Value> {
        let req_id = self.next_server_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            self.pending_client_reqs
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(req_id, tx);
        }
        self.send_json(&json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": method,
            "params": params,
        }));
        match tokio::time::timeout(Duration::from_secs(timeout_secs.max(1)), rx).await {
            Ok(Ok(resp)) => Some(resp),
            _ => {
                self.pending_client_reqs
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(&req_id);
                None
            }
        }
    }
}

#[cfg(test)]
pub(crate) async fn serve_acp_io<R, W>(
    home: Option<PathBuf>,
    default_root: PathBuf,
    yolo: bool,
    input: R,
    mut output: W,
) -> Result<(), String>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (in_tx, in_rx) = mpsc::unbounded_channel::<String>();
    let reader_task = tokio::spawn(async move {
        let mut reader = BufReader::new(input);
        let mut buf = String::new();
        loop {
            buf.clear();
            match reader.read_line(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if in_tx.send(buf.clone()).is_err() {
                        break;
                    }
                }
            }
        }
    });
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
    let writer_task = tokio::spawn(async move {
        while let Some(mut line) = out_rx.recv().await {
            line.push('\n');
            if output.write_all(line.as_bytes()).await.is_err() || output.flush().await.is_err() {
                break;
            }
        }
    });
    let res = serve_acp_channels(home, default_root, yolo, in_rx, out_tx).await;
    let _ = reader_task.await;
    let _ = writer_task.await;
    res
}

async fn serve_acp_channels(
    home: Option<PathBuf>,
    default_root: PathBuf,
    yolo: bool,
    mut in_rx: mpsc::UnboundedReceiver<String>,
    out_tx: mpsc::UnboundedSender<String>,
) -> Result<(), String> {
    let mcp_pool = Arc::new(McpPool::new());
    let ctx = AcpContext {
        home,
        default_root,
        yolo,
        mcp_pool: Arc::clone(&mcp_pool),
        out_tx,
        sessions: Arc::new(StdMutex::new(HashMap::new())),
        pending_client_reqs: Arc::new(StdMutex::new(HashMap::new())),
        next_server_id: Arc::new(AtomicU64::new(1)),
        session_seq: Arc::new(AtomicU64::new(1)),
    };

    while let Some(line) = in_rx.recv().await {
        if line.len() > MAX_ACP_LINE_BYTES {
            continue;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
            ctx.send_error(Value::Null, -32700, "Parse error");
            continue;
        };

        // Incoming response to an agent->client request (e.g. `session/request_permission`).
        if msg.get("method").is_none() {
            if let Some(id_num) = msg.get("id").and_then(Value::as_u64) {
                if let Some(tx) = ctx
                    .pending_client_reqs
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(&id_num)
                {
                    let _ = tx.send(msg);
                }
            }
            continue;
        }

        let method = msg
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let id = msg.get("id").cloned();
        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

        match method.as_str() {
            "initialize" => {
                if let Some(id) = id {
                    let proto = params
                        .get("protocolVersion")
                        .and_then(Value::as_u64)
                        .unwrap_or(1)
                        .min(1);
                    ctx.send_result(
                        id,
                        json!({
                            "protocolVersion": proto,
                            "agentCapabilities": {
                                "loadSession": true,
                                "promptCapabilities": {
                                    "embeddedContext": true,
                                    "image": false,
                                    "audio": false,
                                }
                            },
                            "agentInfo": {
                                "name": "hermes-rs",
                                "title": "Hermes Agent (hsr)",
                                "version": env!("CARGO_PKG_VERSION"),
                            },
                            "authMethods": []
                        }),
                    );
                }
            }
            "authenticate" => {
                if let Some(id) = id {
                    ctx.send_result(id, json!({}));
                }
            }
            "session/new" => {
                if let Some(id) = id {
                    handle_session_new(&ctx, id, &params);
                }
            }
            "session/load" => {
                if let Some(id) = id {
                    handle_session_load(&ctx, id, &params);
                }
            }
            "session/cancel" => {
                handle_session_cancel(&ctx, &params);
            }
            "session/prompt" => {
                if let Some(id) = id {
                    let bg_ctx = ctx.clone();
                    tokio::spawn(async move {
                        handle_session_prompt(bg_ctx, id, params).await;
                    });
                }
            }
            other => {
                if let Some(id) = id {
                    ctx.send_error(id, -32601, format!("Method not found: {other}"));
                }
            }
        }
    }

    // Cancel any active sessions and shut down MCP pool cleanly on EOF.
    {
        let sessions = ctx.sessions.lock().unwrap_or_else(|p| p.into_inner());
        for sess in sessions.values() {
            if let Some(flag) = sess
                .active_cancel
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_ref()
            {
                flag.store(true, Ordering::SeqCst);
            }
        }
    }
    drop(ctx);
    mcp_pool.shutdown().await;
    Ok(())
}

fn resolve_cwd(default_root: &Path, params: &Value) -> PathBuf {
    params
        .get("cwd")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute() && p.is_dir())
        .unwrap_or_else(|| default_root.to_path_buf())
}

fn handle_session_new(ctx: &AcpContext, id: Value, params: &Value) {
    let cwd = resolve_cwd(&ctx.default_root, params);
    let seq = ctx.session_seq.fetch_add(1, Ordering::Relaxed);
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let session_id = format!("acp_{ts:x}_{seq}");
    let entry = Arc::new(AcpSession {
        cwd,
        lock: AsyncMutex::new(()),
        state: StdMutex::new(AcpSessionState::default()),
        active_cancel: StdMutex::new(None),
    });
    ctx.sessions
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(session_id.clone(), entry);
    ctx.send_result(id, json!({ "sessionId": session_id }));
}

fn handle_session_load(ctx: &AcpContext, id: Value, params: &Value) {
    let Some(session_id) = params
        .get("sessionId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        ctx.send_error(id, -32602, "sessionId is required");
        return;
    };
    let cwd = resolve_cwd(&ctx.default_root, params);

    let existing = ctx
        .sessions
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(session_id)
        .cloned();

    let session = if let Some(sess) = existing {
        sess
    } else {
        // Attempt to resume a saved SQLite session by ID if profile home exists.
        let mut init_state = AcpSessionState::default();
        if let Some(home) = ctx.home.as_deref() {
            if let Ok(mut writer) =
                hermes_runtime::storage::SessionWriter::prepare_resume(home, session_id)
            {
                let history = writer.take_history();
                init_state.history = history;
                init_state.db_session_id = Some(session_id.to_owned());
            }
        }
        let created = Arc::new(AcpSession {
            cwd,
            lock: AsyncMutex::new(()),
            state: StdMutex::new(init_state),
            active_cancel: StdMutex::new(None),
        });
        ctx.sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(session_id.to_owned(), Arc::clone(&created));
        created
    };

    // Replay prior messages via `session/update`.
    let msgs: Vec<(String, String)> = {
        let guard = session.state.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .history
            .messages()
            .iter()
            .filter_map(|m| {
                let role = m.get("role")?.as_str()?;
                let content = m.get("content")?.as_str()?;
                if matches!(role, "user" | "assistant") && !content.is_empty() {
                    Some((role.to_owned(), content.to_owned()))
                } else {
                    None
                }
            })
            .collect()
    };
    for (role, text) in msgs {
        let update_kind = if role == "user" {
            "user_message_chunk"
        } else {
            "agent_message_chunk"
        };
        ctx.send_session_update(
            session_id,
            json!({
                "sessionUpdate": update_kind,
                "content": { "type": "text", "text": text },
            }),
        );
    }

    ctx.send_result(id, json!({}));
}

fn handle_session_cancel(ctx: &AcpContext, params: &Value) {
    let Some(session_id) = params.get("sessionId").and_then(Value::as_str) else {
        return;
    };
    let sess = ctx
        .sessions
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(session_id)
        .cloned();
    if let Some(sess) = sess {
        if let Some(flag) = sess
            .active_cancel
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
        {
            flag.store(true, Ordering::SeqCst);
        }
    }
}

fn extract_acp_prompt_text(params: &Value) -> Result<String, String> {
    let Some(raw_prompt) = params.get("prompt") else {
        return Err("prompt is required".to_owned());
    };
    if let Some(s) = raw_prompt.as_str() {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return Err("prompt must be non-empty".to_owned());
        }
        return Ok(trimmed.to_owned());
    }
    let Some(blocks) = raw_prompt.as_array() else {
        return Err("prompt must be an array of content blocks".to_owned());
    };
    let mut parts = Vec::new();
    for block in blocks {
        let kind = block.get("type").and_then(Value::as_str).unwrap_or("text");
        match kind {
            "text" => {
                if let Some(t) = block.get("text").and_then(Value::as_str) {
                    if !t.is_empty() {
                        parts.push(t.to_owned());
                    }
                }
            }
            "resource" => {
                if let Some(res) = block.get("resource").and_then(Value::as_object) {
                    let uri = res.get("uri").and_then(Value::as_str).unwrap_or("resource");
                    if let Some(text) = res.get("text").and_then(Value::as_str) {
                        parts.push(format!("[Embedded resource {uri}]\n{text}"));
                    }
                }
            }
            "resource_link" => {
                let uri = block.get("uri").and_then(Value::as_str).unwrap_or("");
                let name = block.get("name").and_then(Value::as_str).unwrap_or(uri);
                if !uri.is_empty() {
                    parts.push(format!("[Resource link: {name} ({uri})]"));
                }
            }
            _ => {}
        }
    }
    let joined = parts.join("\n\n");
    if joined.trim().is_empty() {
        return Err("prompt contains no text content".to_owned());
    }
    Ok(joined)
}

async fn handle_session_prompt(ctx: AcpContext, id: Value, params: Value) {
    let Some(session_id) = params
        .get("sessionId")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .filter(|s| !s.is_empty())
    else {
        ctx.send_error(id, -32602, "sessionId is required");
        return;
    };
    let input = match extract_acp_prompt_text(&params) {
        Ok(text) => text,
        Err(err) => {
            ctx.send_error(id, -32602, err);
            return;
        }
    };
    let Some(session) = ctx
        .sessions
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&session_id)
        .cloned()
    else {
        ctx.send_error(id, -32004, format!("unknown sessionId '{session_id}'"));
        return;
    };

    let _session_guard = session.lock.lock().await;
    let cancel = Arc::new(AtomicBool::new(false));
    *session
        .active_cancel
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = Some(Arc::clone(&cancel));

    let request = match chat::prepare_platform_request_with_yolo(
        ctx.home.as_deref(),
        &session.cwd,
        "cli",
        input,
        session_id.clone(),
        None,
        None,
        ctx.yolo,
    ) {
        Ok(req) => req,
        Err(err) => {
            *session
                .active_cancel
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = None;
            ctx.send_error(id, -32603, err);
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

    let ev_ctx = ctx.clone();
    let ev_sid = session_id.clone();
    let perm_ctx = ctx.clone();
    let perm_sid = session_id.clone();
    let perm_cancel = Arc::clone(&cancel);

    let turn_res = chat::run_gateway_turn(
        ctx.home.as_deref(),
        request,
        &mut history,
        &mut db_session_id,
        &mut caller_compaction,
        None,
        ctx.mcp_pool.as_ref(),
        cancel.as_ref(),
        move |event| match event {
            TurnEvent::Text(delta) if !delta.is_empty() => {
                ev_ctx.send_session_update(
                    &ev_sid,
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": delta },
                    }),
                );
            }
            TurnEvent::Reasoning(delta) if !delta.is_empty() => {
                ev_ctx.send_session_update(
                    &ev_sid,
                    json!({
                        "sessionUpdate": "agent_thought_chunk",
                        "content": { "type": "text", "text": delta },
                    }),
                );
            }
            TurnEvent::ToolStarted { name, call_id, .. } => {
                let kind = match name {
                    "read_file" | "search_files" => "read",
                    "write_file" | "patch" => "edit",
                    "terminal" | "execute_code" => "execute",
                    "web_search" | "web_extract" => "fetch",
                    _ => "other",
                };
                ev_ctx.send_session_update(
                    &ev_sid,
                    json!({
                        "sessionUpdate": "tool_call",
                        "toolCallId": call_id,
                        "title": name,
                        "kind": kind,
                        "status": "in_progress",
                    }),
                );
            }
            TurnEvent::ToolFinished {
                name,
                call_id,
                succeeded,
                ..
            } => {
                let status = if succeeded { "completed" } else { "failed" };
                ev_ctx.send_session_update(
                    &ev_sid,
                    json!({
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": call_id,
                        "title": name,
                        "status": status,
                    }),
                );
            }
            _ => {}
        },
        move |req: ApprovalRequest| {
            let pctx = perm_ctx.clone();
            let psid = perm_sid.clone();
            let pcancel = Arc::clone(&perm_cancel);
            async move { handle_acp_permission(pctx, psid, pcancel, req).await }
        },
    )
    .await;

    {
        let mut guard = session.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.history = history;
        guard.db_session_id = db_session_id;
        guard.caller_compaction = caller_compaction;
    }
    *session
        .active_cancel
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = None;

    match turn_res {
        Ok(res) => match res.status {
            GatewayTurnStatus::Completed => {
                let stop_reason = if cancel.load(Ordering::SeqCst) {
                    "cancelled"
                } else {
                    "end_turn"
                };
                ctx.send_result(id, json!({ "stopReason": stop_reason }));
            }
            GatewayTurnStatus::Interrupted => {
                ctx.send_result(id, json!({ "stopReason": "cancelled" }));
            }
            GatewayTurnStatus::Failed(err) => {
                ctx.send_error(id, -32603, err);
            }
        },
        Err(err) => {
            ctx.send_error(id, -32603, err);
        }
    }
}

async fn handle_acp_permission(
    ctx: AcpContext,
    session_id: String,
    cancel: Arc<AtomicBool>,
    req: ApprovalRequest,
) -> ApprovalDecision {
    if cancel.load(Ordering::SeqCst) {
        return ApprovalDecision::Denied;
    }
    if matches!(req.action, ApprovalAction::Clarify) {
        return ApprovalDecision::Unavailable;
    }
    let (title, kind) = match req.action {
        ApprovalAction::CreateFile => ("Create file", "edit"),
        ApprovalAction::ReplaceFile => ("Edit file", "edit"),
        ApprovalAction::RunCommand => ("Run shell command", "execute"),
        ApprovalAction::RunCode => ("Run Python code", "execute"),
        ApprovalAction::ManageSkills => ("Manage skills", "edit"),
        ApprovalAction::McpCall => ("Call MCP tool", "other"),
        ApprovalAction::Clarify => ("Clarify", "other"),
    };
    let call_id = format!("perm_{}", ctx.next_server_id.load(Ordering::Relaxed));
    let params = json!({
        "sessionId": session_id,
        "toolCall": {
            "toolCallId": call_id,
            "title": format!("{title}: {}", req.target),
            "kind": kind,
            "rawInput": {
                "target": req.target,
                "content": req.content,
            }
        },
        "options": [
            { "optionId": "allow_once", "name": "Allow once", "kind": "allow_once" },
            { "optionId": "reject_once", "name": "Reject", "kind": "reject_once" }
        ]
    });
    let timeout_secs = u64::from(req.timeout_secs.max(1));
    let Some(resp) = ctx
        .request_client("session/request_permission", params, timeout_secs)
        .await
    else {
        return ApprovalDecision::TimedOut;
    };
    let outcome = resp.pointer("/result/outcome");
    let kind = outcome
        .and_then(|o| o.get("outcome"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let option_id = outcome
        .and_then(|o| o.get("optionId"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if kind == "selected" && option_id.starts_with("allow") {
        ApprovalDecision::Approved
    } else {
        ApprovalDecision::Denied
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn acp_stdio_initialize_session_prompt_permission_and_load() {
        // 1. Mock OpenAI LLM: step 0 calls write_file (triggers session/request_permission),
        //    step 1 returns final text.
        let llm_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let llm_addr = llm_listener.local_addr().unwrap();
        let step = Arc::new(AtomicUsize::new(0));
        let step_srv = Arc::clone(&step);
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
                    let sse = if idx == 0 {
                        format!(
                            "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                            json!({
                                "choices": [{
                                    "index": 0,
                                    "delta": {
                                        "role": "assistant",
                                        "tool_calls": [{
                                            "index": 0,
                                            "id": "call_acp_write",
                                            "type": "function",
                                            "function": {
                                                "name": "write_file",
                                                "arguments": "{\"path\":\"acp_ok.txt\",\"content\":\"written via ACP\"}"
                                            }
                                        }]
                                    },
                                    "finish_reason": null
                                }]
                            }),
                            json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]})
                        )
                    } else {
                        format!(
                            "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                            json!({"choices": [{"index": 0, "delta": {"role": "assistant", "content": "Done via ACP!"}, "finish_reason": null}]}),
                            json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]})
                        )
                    };
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        sse.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(sse.as_bytes()).await;
                    let _ = stream.flush().await;
                });
            }
        });

        let tmp = std::env::temp_dir().join(format!(
            "hsr-acp-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let home_dir = tmp.join("home");
        let workdir = tmp.join("work");
        std::fs::create_dir_all(&home_dir).unwrap();
        std::fs::create_dir_all(&workdir).unwrap();
        std::fs::write(
            home_dir.join("config.yaml"),
            format!(
                "model:\n  default: mock-model\n  base_url: http://{llm_addr}/v1\n  api_key: dummy\napprovals:\n  mode: ask\n"
            ),
        )
        .unwrap();

        let (mut client_w, server_r) = tokio::io::duplex(64 * 1024);
        let (server_w, client_r) = tokio::io::duplex(64 * 1024);
        let mut client_lines = BufReader::new(client_r).lines();

        let acp_task = tokio::spawn(serve_acp_io(
            Some(home_dir),
            workdir.clone(),
            false,
            server_r,
            server_w,
        ));

        async fn send(w: &mut tokio::io::DuplexStream, msg: Value) {
            let mut s = serde_json::to_string(&msg).unwrap();
            s.push('\n');
            w.write_all(s.as_bytes()).await.unwrap();
            w.flush().await.unwrap();
        }

        // 1. initialize
        send(
            &mut client_w,
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": 1}}),
        )
        .await;
        let init_resp: Value =
            serde_json::from_str(&client_lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(init_resp["id"], 1);
        assert_eq!(init_resp["result"]["agentInfo"]["name"], "hermes-rs");
        assert_eq!(
            init_resp["result"]["agentCapabilities"]["loadSession"],
            true
        );

        // 2. session/new
        send(
            &mut client_w,
            json!({"jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {"cwd": workdir}}),
        )
        .await;
        let new_resp: Value =
            serde_json::from_str(&client_lines.next_line().await.unwrap().unwrap()).unwrap();
        let sid = new_resp["result"]["sessionId"].as_str().unwrap().to_owned();

        // 3. session/prompt -> expect tool_call, session/request_permission, tool_call_update, agent_message_chunk, end_turn
        send(
            &mut client_w,
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "session/prompt",
                "params": {
                    "sessionId": sid,
                    "prompt": [{"type": "text", "text": "Write acp_ok.txt"}]
                }
            }),
        )
        .await;

        let mut saw_tool_call = false;
        let mut saw_perm_req = false;
        let mut saw_chunk = false;
        let mut prompt_done = false;

        while let Ok(Some(line)) =
            tokio::time::timeout(Duration::from_secs(30), client_lines.next_line())
                .await
                .unwrap()
        {
            let msg: Value = serde_json::from_str(&line).unwrap();
            if msg.get("method").and_then(Value::as_str) == Some("session/request_permission") {
                saw_perm_req = true;
                let perm_id = msg["id"].clone();
                send(
                    &mut client_w,
                    json!({
                        "jsonrpc": "2.0",
                        "id": perm_id,
                        "result": {
                            "outcome": { "outcome": "selected", "optionId": "allow_once" }
                        }
                    }),
                )
                .await;
            } else if msg.get("method").and_then(Value::as_str) == Some("session/update") {
                let kind = msg
                    .pointer("/params/update/sessionUpdate")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if kind == "tool_call" {
                    saw_tool_call = true;
                } else if kind == "agent_message_chunk"
                    && msg
                        .pointer("/params/update/content/text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .contains("Done via ACP!")
                {
                    saw_chunk = true;
                }
            } else if msg.get("id") == Some(&json!(3)) {
                assert_eq!(msg["result"]["stopReason"], "end_turn");
                prompt_done = true;
                break;
            }
        }
        assert!(saw_tool_call, "expected tool_call update");
        assert!(saw_perm_req, "expected session/request_permission");
        assert!(saw_chunk, "expected agent_message_chunk");
        assert!(prompt_done, "expected prompt response");
        assert_eq!(
            std::fs::read_to_string(workdir.join("acp_ok.txt")).unwrap(),
            "written via ACP"
        );

        // 4. session/load replays transcript
        send(
            &mut client_w,
            json!({"jsonrpc": "2.0", "id": 4, "method": "session/load", "params": {"sessionId": sid}}),
        )
        .await;
        let mut saw_replay = false;
        while let Ok(Some(line)) =
            tokio::time::timeout(Duration::from_secs(15), client_lines.next_line())
                .await
                .unwrap()
        {
            let msg: Value = serde_json::from_str(&line).unwrap();
            if msg.pointer("/params/update/sessionUpdate") == Some(&json!("agent_message_chunk")) {
                saw_replay = true;
            }
            if msg.get("id") == Some(&json!(4)) {
                break;
            }
        }
        assert!(
            saw_replay,
            "expected session/load to replay assistant message"
        );

        drop(client_w);
        acp_task.await.unwrap().unwrap();
        llm_task.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
