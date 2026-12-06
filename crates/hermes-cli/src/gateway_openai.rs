//! OpenAI-compatible HTTP endpoints for `hsr gateway run`:
//! - `GET  /v1/models`
//! - `GET  /v1/models/{id}`
//! - `POST /v1/chat/completions` (streaming SSE and non-streaming JSON)
//! - `POST /v1/responses` (streaming SSE and non-streaming JSON, with `previous_response_id`)

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hermes_runtime::turn::{ApprovalAction, ApprovalDecision, ApprovalRequest, TurnEvent};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::net::TcpStream;
use tokio::sync::mpsc;

use crate::chat::{self, GatewayTurnStatus};
use crate::gateway::{
    flush_timeout, write_all_timeout, write_json_cors, write_session_link, GatewayState,
    SessionEntry, SSE_KEEPALIVE_SECS,
};

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn openai_error(message: impl Into<String>, kind: &str, code: Option<&str>) -> Value {
    json!({
        "error": {
            "message": message.into(),
            "type": kind,
            "code": code,
        }
    })
}

pub(crate) async fn handle_list_models(
    stream: &mut TcpStream,
    cors: Option<&str>,
    state: &GatewayState,
) -> std::io::Result<()> {
    let created = unix_now();
    let payload = json!({
        "object": "list",
        "data": [
            {
                "id": state.model_name,
                "object": "model",
                "created": created,
                "owned_by": "hermes-agent",
            }
        ]
    });
    write_json_cors(stream, 200, "OK", &payload, cors).await
}

pub(crate) async fn handle_get_model(
    stream: &mut TcpStream,
    model_id: &str,
    cors: Option<&str>,
    state: &GatewayState,
) -> std::io::Result<()> {
    if model_id == state.model_name || model_id == "hermes-agent" {
        let payload = json!({
            "id": model_id,
            "object": "model",
            "created": unix_now(),
            "owned_by": "hermes-agent",
        });
        write_json_cors(stream, 200, "OK", &payload, cors).await
    } else {
        write_json_cors(
            stream,
            404,
            "Not Found",
            &openai_error(
                format!("model '{model_id}' not found"),
                "invalid_request_error",
                Some("model_not_found"),
            ),
            cors,
        )
        .await
    }
}

#[derive(Deserialize)]
struct ChatCompletionsBody {
    #[serde(default)]
    model: Option<String>,
    messages: Vec<OpenAiMessage>,
    #[serde(default)]
    stream: bool,
    #[serde(default)]
    stream_options: Option<StreamOptions>,
    #[serde(default)]
    user: Option<String>,
}

#[derive(Deserialize)]
struct StreamOptions {
    #[serde(default)]
    include_usage: bool,
}

#[derive(Deserialize)]
struct OpenAiMessage {
    role: String,
    #[serde(default)]
    content: Value,
}

fn extract_text_content(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => {
            let mut buf = Vec::new();
            for part in parts {
                if let Some(s) = part.as_str() {
                    if !s.is_empty() {
                        buf.push(s.to_owned());
                    }
                    continue;
                }
                if let Some(obj) = part.as_object() {
                    let kind = obj.get("type").and_then(Value::as_str).unwrap_or("");
                    if matches!(kind, "text" | "input_text" | "output_text" | "") {
                        if let Some(text) = obj.get("text").and_then(Value::as_str) {
                            if !text.is_empty() {
                                buf.push(text.to_owned());
                            }
                        }
                    }
                }
            }
            buf.join("\n")
        }
        _ => String::new(),
    }
}

struct ParsedChatInput {
    instructions: Option<String>,
    history: Option<Vec<Value>>,
    input: String,
}

fn split_openai_messages(messages: &[OpenAiMessage]) -> Result<ParsedChatInput, String> {
    if messages.is_empty() {
        return Err("messages must be a non-empty array".to_owned());
    }
    let mut system_parts = Vec::new();
    let mut convo: Vec<(String, String)> = Vec::new();
    for msg in messages {
        let role = msg.role.trim();
        let text = extract_text_content(&msg.content);
        match role {
            "system" | "developer" => {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    system_parts.push(trimmed.to_owned());
                }
            }
            "user" | "assistant" => {
                convo.push((role.to_owned(), text));
            }
            other => {
                return Err(format!("unsupported message role '{other}'"));
            }
        }
    }
    let last_user_idx = convo
        .iter()
        .rposition(|(role, _)| role == "user")
        .ok_or_else(|| "messages must contain at least one 'user' message".to_owned())?;
    let input = convo[last_user_idx].1.clone();
    if input.trim().is_empty() {
        return Err("latest user message must be non-empty".to_owned());
    }
    let history_items: Vec<Value> = convo[..last_user_idx]
        .iter()
        .map(|(role, text)| json!({ "role": role, "content": text }))
        .collect();
    let instructions = (!system_parts.is_empty()).then(|| system_parts.join("\n\n"));
    let history = (!history_items.is_empty()).then_some(history_items);
    Ok(ParsedChatInput {
        instructions,
        history,
        input,
    })
}

enum StreamChunk {
    Text(String),
    Reasoning(String),
    Done {
        output: String,
        input_tokens: u64,
        output_tokens: u64,
    },
    Error(String),
}

#[allow(clippy::too_many_arguments)]
async fn run_sync_or_stream_turn(
    state: GatewayState,
    session: Arc<SessionEntry>,
    session_id: String,
    input: String,
    conversation_history: Option<Vec<Value>>,
    instructions: Option<String>,
    cancel: Arc<AtomicBool>,
    tx: mpsc::Sender<StreamChunk>,
) {
    let _session_guard = session.lock.lock().await;
    let Ok(_run_permit) = state.run_semaphore.acquire().await else {
        let _ = tx
            .send(StreamChunk::Error("server shutting down".to_owned()))
            .await;
        return;
    };
    if cancel.load(Ordering::SeqCst) {
        return;
    }

    let request = match chat::prepare_gateway_request(
        state.home.as_deref(),
        &state.root,
        input,
        session_id.clone(),
        instructions,
    ) {
        Ok(req) => req,
        Err(err) => {
            let _ = tx.send(StreamChunk::Error(err)).await;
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

    let ev_tx = tx.clone();
    let turn_res = chat::run_gateway_turn(
        state.home.as_deref(),
        request,
        &mut history,
        &mut db_session_id,
        &mut caller_compaction,
        conversation_history,
        state.mcp_pool.as_ref(),
        cancel.as_ref(),
        move |event| match event {
            TurnEvent::Text(delta) if !delta.is_empty() => {
                let _ = ev_tx.try_send(StreamChunk::Text(delta.to_owned()));
            }
            TurnEvent::Reasoning(delta) if !delta.is_empty() => {
                let _ = ev_tx.try_send(StreamChunk::Reasoning(delta.to_owned()));
            }
            _ => {}
        },
        move |req: ApprovalRequest| async move {
            match req.action {
                ApprovalAction::Clarify => ApprovalDecision::Unavailable,
                _ => ApprovalDecision::Denied,
            }
        },
    )
    .await;

    if let (Some(home), Some(db_id)) = (state.home.as_deref(), db_session_id.clone()) {
        let links = home.join("cache").join("gateway_sessions");
        let sid = session_id.clone();
        let _ = tokio::task::spawn_blocking(move || write_session_link(&links, &sid, &db_id)).await;
    }
    {
        let mut guard = session.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.history = history;
        guard.db_session_id = db_session_id;
        guard.caller_compaction = caller_compaction;
    }

    match turn_res {
        Ok(res) => match res.status {
            GatewayTurnStatus::Completed | GatewayTurnStatus::Interrupted => {
                let _ = tx
                    .send(StreamChunk::Done {
                        output: res.output,
                        input_tokens: res.input_tokens,
                        output_tokens: res.output_tokens,
                    })
                    .await;
            }
            GatewayTurnStatus::Failed(err) => {
                let _ = tx.send(StreamChunk::Error(err)).await;
            }
        },
        Err(err) => {
            let _ = tx.send(StreamChunk::Error(err)).await;
        }
    }
}

pub(crate) async fn handle_chat_completions(
    stream: &mut TcpStream,
    headers: &HashMap<String, String>,
    body: &[u8],
    cors: Option<&str>,
    state: GatewayState,
) -> std::io::Result<()> {
    let parsed: ChatCompletionsBody = match serde_json::from_slice(body) {
        Ok(b) => b,
        Err(err) => {
            return write_json_cors(
                stream,
                400,
                "Bad Request",
                &openai_error(
                    format!("invalid JSON: {err}"),
                    "invalid_request_error",
                    None,
                ),
                cors,
            )
            .await;
        }
    };
    let split = match split_openai_messages(&parsed.messages) {
        Ok(s) => s,
        Err(err) => {
            return write_json_cors(
                stream,
                400,
                "Bad Request",
                &openai_error(err, "invalid_request_error", None),
                cors,
            )
            .await;
        }
    };

    let seq = state.counter.fetch_add(1, Ordering::Relaxed);
    let created = unix_now();
    let completion_id = format!("chatcmpl-{created:x}-{seq}");
    let model_label = parsed
        .model
        .filter(|m| !m.trim().is_empty())
        .unwrap_or_else(|| state.model_name.clone());

    let explicit_session = headers
        .get("x-hermes-session-key")
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            parsed
                .user
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|u| format!("openai_user:{u}"))
        });
    let session_id = explicit_session
        .clone()
        .unwrap_or_else(|| format!("chatcmpl_sess_{created:x}_{seq}"));
    let session = {
        let mut sessions = state.sessions.lock().unwrap_or_else(|p| p.into_inner());
        sessions.get_or_create(&session_id)
    };
    let cancel = Arc::new(AtomicBool::new(false));
    let (tx, mut rx) = mpsc::channel::<StreamChunk>(256);

    let bg_cancel = Arc::clone(&cancel);
    tokio::spawn(run_sync_or_stream_turn(
        state,
        session,
        session_id,
        split.input,
        split.history,
        split.instructions,
        bg_cancel,
        tx,
    ));

    if !parsed.stream {
        while let Some(msg) = rx.recv().await {
            match msg {
                StreamChunk::Text(_) | StreamChunk::Reasoning(_) => {}
                StreamChunk::Done {
                    output,
                    input_tokens,
                    output_tokens,
                } => {
                    let payload = json!({
                        "id": completion_id,
                        "object": "chat.completion",
                        "created": created,
                        "model": model_label,
                        "choices": [
                            {
                                "index": 0,
                                "message": {
                                    "role": "assistant",
                                    "content": output,
                                },
                                "finish_reason": "stop",
                            }
                        ],
                        "usage": {
                            "prompt_tokens": input_tokens,
                            "completion_tokens": output_tokens,
                            "total_tokens": input_tokens.saturating_add(output_tokens),
                        }
                    });
                    return write_json_cors(stream, 200, "OK", &payload, cors).await;
                }
                StreamChunk::Error(err) => {
                    return write_json_cors(
                        stream,
                        502,
                        "Bad Gateway",
                        &openai_error(err, "server_error", None),
                        cors,
                    )
                    .await;
                }
            }
        }
        return write_json_cors(
            stream,
            500,
            "Internal Server Error",
            &openai_error("run terminated without output", "server_error", None),
            cors,
        )
        .await;
    }

    // Streaming SSE response.
    let cors_headers = match cors {
        Some(origin) => format!("Access-Control-Allow-Origin: {origin}\r\nVary: Origin\r\n"),
        None => String::new(),
    };
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\n{cors_headers}Connection: close\r\n\r\n"
    );
    if write_all_timeout(stream, head.as_bytes()).await.is_err() {
        cancel.store(true, Ordering::SeqCst);
        return Ok(());
    }
    let role_chunk = json!({
        "id": completion_id,
        "object": "chat.completion.chunk",
        "created": created,
        "model": model_label,
        "choices": [{"index": 0, "delta": {"role": "assistant"}, "finish_reason": null}],
    });
    if write_sse_data(stream, &role_chunk).await.is_err() {
        cancel.store(true, Ordering::SeqCst);
        return Ok(());
    }

    let include_usage = parsed
        .stream_options
        .as_ref()
        .is_some_and(|o| o.include_usage);
    let mut streamed_any_text = false;

    loop {
        match tokio::time::timeout(Duration::from_secs(SSE_KEEPALIVE_SECS), rx.recv()).await {
            Ok(Some(StreamChunk::Text(delta))) => {
                streamed_any_text = true;
                let chunk = json!({
                    "id": completion_id,
                    "object": "chat.completion.chunk",
                    "created": created,
                    "model": model_label,
                    "choices": [{"index": 0, "delta": {"content": delta}, "finish_reason": null}],
                });
                if write_sse_data(stream, &chunk).await.is_err() {
                    cancel.store(true, Ordering::SeqCst);
                    return Ok(());
                }
            }
            Ok(Some(StreamChunk::Reasoning(delta))) => {
                let chunk = json!({
                    "id": completion_id,
                    "object": "chat.completion.chunk",
                    "created": created,
                    "model": model_label,
                    "choices": [{"index": 0, "delta": {"reasoning_content": delta}, "finish_reason": null}],
                });
                if write_sse_data(stream, &chunk).await.is_err() {
                    cancel.store(true, Ordering::SeqCst);
                    return Ok(());
                }
            }
            Ok(Some(StreamChunk::Done {
                output,
                input_tokens,
                output_tokens,
            })) => {
                if !streamed_any_text && !output.is_empty() {
                    let chunk = json!({
                        "id": completion_id,
                        "object": "chat.completion.chunk",
                        "created": created,
                        "model": model_label,
                        "choices": [{"index": 0, "delta": {"content": output}, "finish_reason": null}],
                    });
                    if write_sse_data(stream, &chunk).await.is_err() {
                        return Ok(());
                    }
                }
                let final_chunk = json!({
                    "id": completion_id,
                    "object": "chat.completion.chunk",
                    "created": created,
                    "model": model_label,
                    "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
                });
                let _ = write_sse_data(stream, &final_chunk).await;
                if include_usage {
                    let usage_chunk = json!({
                        "id": completion_id,
                        "object": "chat.completion.chunk",
                        "created": created,
                        "model": model_label,
                        "choices": [],
                        "usage": {
                            "prompt_tokens": input_tokens,
                            "completion_tokens": output_tokens,
                            "total_tokens": input_tokens.saturating_add(output_tokens),
                        }
                    });
                    let _ = write_sse_data(stream, &usage_chunk).await;
                }
                let _ = write_all_timeout(stream, b"data: [DONE]\n\n").await;
                let _ = flush_timeout(stream).await;
                return Ok(());
            }
            Ok(Some(StreamChunk::Error(err))) => {
                let err_chunk = openai_error(err, "server_error", None);
                let _ = write_sse_data(stream, &err_chunk).await;
                let _ = write_all_timeout(stream, b"data: [DONE]\n\n").await;
                let _ = flush_timeout(stream).await;
                return Ok(());
            }
            Ok(None) => {
                let _ = write_all_timeout(stream, b"data: [DONE]\n\n").await;
                let _ = flush_timeout(stream).await;
                return Ok(());
            }
            Err(_) => {
                if write_all_timeout(stream, b": keepalive\n\n").await.is_err()
                    || flush_timeout(stream).await.is_err()
                {
                    cancel.store(true, Ordering::SeqCst);
                    return Ok(());
                }
            }
        }
    }
}

#[derive(Deserialize)]
struct ResponsesBody {
    #[serde(default)]
    model: Option<String>,
    input: Value,
    #[serde(default)]
    instructions: Option<String>,
    #[serde(default)]
    previous_response_id: Option<String>,
    #[serde(default)]
    stream: bool,
}

fn parse_responses_input(
    raw_input: &Value,
    explicit_instructions: Option<String>,
) -> Result<ParsedChatInput, String> {
    match raw_input {
        Value::String(s) => {
            if s.trim().is_empty() {
                return Err("input must be non-empty".to_owned());
            }
            Ok(ParsedChatInput {
                instructions: explicit_instructions
                    .map(|v| v.trim().to_owned())
                    .filter(|v| !v.is_empty()),
                history: None,
                input: s.clone(),
            })
        }
        Value::Array(items) => {
            let mut msgs = Vec::with_capacity(items.len());
            for item in items {
                let obj = item
                    .as_object()
                    .ok_or_else(|| "input array items must be objects".to_owned())?;
                let role = obj
                    .get("role")
                    .and_then(Value::as_str)
                    .unwrap_or("user")
                    .to_owned();
                let content = obj.get("content").cloned().unwrap_or(Value::Null);
                msgs.push(OpenAiMessage { role, content });
            }
            let mut parsed = split_openai_messages(&msgs)?;
            if let Some(inst) = explicit_instructions
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
            {
                parsed.instructions = match parsed.instructions {
                    Some(existing) => Some(format!("{inst}\n\n{existing}")),
                    None => Some(inst),
                };
            }
            Ok(parsed)
        }
        _ => Err("input must be a string or an array of message objects".to_owned()),
    }
}

pub(crate) async fn handle_responses(
    stream: &mut TcpStream,
    headers: &HashMap<String, String>,
    body: &[u8],
    cors: Option<&str>,
    state: GatewayState,
) -> std::io::Result<()> {
    let parsed: ResponsesBody = match serde_json::from_slice(body) {
        Ok(b) => b,
        Err(err) => {
            return write_json_cors(
                stream,
                400,
                "Bad Request",
                &openai_error(
                    format!("invalid JSON: {err}"),
                    "invalid_request_error",
                    None,
                ),
                cors,
            )
            .await;
        }
    };
    let split = match parse_responses_input(&parsed.input, parsed.instructions) {
        Ok(s) => s,
        Err(err) => {
            return write_json_cors(
                stream,
                400,
                "Bad Request",
                &openai_error(err, "invalid_request_error", None),
                cors,
            )
            .await;
        }
    };

    let seq = state.counter.fetch_add(1, Ordering::Relaxed);
    let created = unix_now();
    let response_id = format!("resp_{created:x}_{seq}");
    let message_id = format!("msg_{created:x}_{seq}");
    let model_label = parsed
        .model
        .filter(|m| !m.trim().is_empty())
        .unwrap_or_else(|| state.model_name.clone());

    let header_session = headers
        .get("x-hermes-session-key")
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let prev_session = parsed
        .previous_response_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|prev_id| state.lookup_response_session(prev_id));

    let session_id = header_session
        .or(prev_session)
        .unwrap_or_else(|| format!("resp_sess_{created:x}_{seq}"));
    state.record_response_session(response_id.clone(), session_id.clone());

    let session = {
        let mut sessions = state.sessions.lock().unwrap_or_else(|p| p.into_inner());
        sessions.get_or_create(&session_id)
    };
    let cancel = Arc::new(AtomicBool::new(false));
    let (tx, mut rx) = mpsc::channel::<StreamChunk>(256);

    let bg_cancel = Arc::clone(&cancel);
    tokio::spawn(run_sync_or_stream_turn(
        state,
        session,
        session_id,
        split.input,
        split.history,
        split.instructions,
        bg_cancel,
        tx,
    ));

    if !parsed.stream {
        while let Some(msg) = rx.recv().await {
            match msg {
                StreamChunk::Text(_) | StreamChunk::Reasoning(_) => {}
                StreamChunk::Done {
                    output,
                    input_tokens,
                    output_tokens,
                } => {
                    let payload = build_response_object(
                        &response_id,
                        &message_id,
                        created,
                        &model_label,
                        "completed",
                        &output,
                        input_tokens,
                        output_tokens,
                    );
                    return write_json_cors(stream, 200, "OK", &payload, cors).await;
                }
                StreamChunk::Error(err) => {
                    return write_json_cors(
                        stream,
                        502,
                        "Bad Gateway",
                        &openai_error(err, "server_error", None),
                        cors,
                    )
                    .await;
                }
            }
        }
        return write_json_cors(
            stream,
            500,
            "Internal Server Error",
            &openai_error("run terminated without output", "server_error", None),
            cors,
        )
        .await;
    }

    // Streaming Responses SSE.
    let cors_headers = match cors {
        Some(origin) => format!("Access-Control-Allow-Origin: {origin}\r\nVary: Origin\r\n"),
        None => String::new(),
    };
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\n{cors_headers}Connection: close\r\n\r\n"
    );
    if write_all_timeout(stream, head.as_bytes()).await.is_err() {
        cancel.store(true, Ordering::SeqCst);
        return Ok(());
    }

    let created_obj = build_response_object(
        &response_id,
        &message_id,
        created,
        &model_label,
        "in_progress",
        "",
        0,
        0,
    );
    if write_named_sse(
        stream,
        "response.created",
        &json!({"type": "response.created", "response": created_obj}),
    )
    .await
    .is_err()
        || write_named_sse(
            stream,
            "response.in_progress",
            &json!({"type": "response.in_progress", "response": created_obj}),
        )
        .await
        .is_err()
        || write_named_sse(
            stream,
            "response.output_item.added",
            &json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": {
                    "id": message_id,
                    "type": "message",
                    "role": "assistant",
                    "status": "in_progress",
                    "content": [],
                }
            }),
        )
        .await
        .is_err()
        || write_named_sse(
            stream,
            "response.content_part.added",
            &json!({
                "type": "response.content_part.added",
                "item_id": message_id,
                "output_index": 0,
                "content_index": 0,
                "part": {"type": "output_text", "text": "", "annotations": []},
            }),
        )
        .await
        .is_err()
    {
        cancel.store(true, Ordering::SeqCst);
        return Ok(());
    }

    let mut streamed_any_text = false;
    loop {
        match tokio::time::timeout(Duration::from_secs(SSE_KEEPALIVE_SECS), rx.recv()).await {
            Ok(Some(StreamChunk::Text(delta))) => {
                streamed_any_text = true;
                if write_named_sse(
                    stream,
                    "response.output_text.delta",
                    &json!({
                        "type": "response.output_text.delta",
                        "item_id": message_id,
                        "output_index": 0,
                        "content_index": 0,
                        "delta": delta,
                    }),
                )
                .await
                .is_err()
                {
                    cancel.store(true, Ordering::SeqCst);
                    return Ok(());
                }
            }
            Ok(Some(StreamChunk::Reasoning(_))) => {}
            Ok(Some(StreamChunk::Done {
                output,
                input_tokens,
                output_tokens,
            })) => {
                if !streamed_any_text && !output.is_empty() {
                    let _ = write_named_sse(
                        stream,
                        "response.output_text.delta",
                        &json!({
                            "type": "response.output_text.delta",
                            "item_id": message_id,
                            "output_index": 0,
                            "content_index": 0,
                            "delta": output,
                        }),
                    )
                    .await;
                }
                let _ = write_named_sse(
                    stream,
                    "response.output_text.done",
                    &json!({
                        "type": "response.output_text.done",
                        "item_id": message_id,
                        "output_index": 0,
                        "content_index": 0,
                        "text": output,
                    }),
                )
                .await;
                let _ = write_named_sse(
                    stream,
                    "response.content_part.done",
                    &json!({
                        "type": "response.content_part.done",
                        "item_id": message_id,
                        "output_index": 0,
                        "content_index": 0,
                        "part": {"type": "output_text", "text": output, "annotations": []},
                    }),
                )
                .await;
                let _ = write_named_sse(
                    stream,
                    "response.output_item.done",
                    &json!({
                        "type": "response.output_item.done",
                        "output_index": 0,
                        "item": {
                            "id": message_id,
                            "type": "message",
                            "role": "assistant",
                            "status": "completed",
                            "content": [{"type": "output_text", "text": output, "annotations": []}],
                        }
                    }),
                )
                .await;
                let completed = build_response_object(
                    &response_id,
                    &message_id,
                    created,
                    &model_label,
                    "completed",
                    &output,
                    input_tokens,
                    output_tokens,
                );
                let _ = write_named_sse(
                    stream,
                    "response.completed",
                    &json!({"type": "response.completed", "response": completed}),
                )
                .await;
                let _ = flush_timeout(stream).await;
                return Ok(());
            }
            Ok(Some(StreamChunk::Error(err))) => {
                let _ = write_named_sse(
                    stream,
                    "error",
                    &json!({"type": "error", "error": {"message": err, "type": "server_error"}}),
                )
                .await;
                let _ = flush_timeout(stream).await;
                return Ok(());
            }
            Ok(None) => return Ok(()),
            Err(_) => {
                if write_all_timeout(stream, b": keepalive\n\n").await.is_err()
                    || flush_timeout(stream).await.is_err()
                {
                    cancel.store(true, Ordering::SeqCst);
                    return Ok(());
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build_response_object(
    response_id: &str,
    message_id: &str,
    created: u64,
    model: &str,
    status: &str,
    output_text: &str,
    input_tokens: u64,
    output_tokens: u64,
) -> Value {
    json!({
        "id": response_id,
        "object": "response",
        "created_at": created,
        "status": status,
        "model": model,
        "output": [
            {
                "id": message_id,
                "type": "message",
                "role": "assistant",
                "status": status,
                "content": [
                    {
                        "type": "output_text",
                        "text": output_text,
                        "annotations": [],
                    }
                ]
            }
        ],
        "output_text": output_text,
        "usage": {
            "input_tokens": input_tokens,
            "output_tokens": output_tokens,
            "total_tokens": input_tokens.saturating_add(output_tokens),
        }
    })
}

async fn write_sse_data(stream: &mut TcpStream, payload: &Value) -> std::io::Result<()> {
    let line = format!("data: {payload}\n\n");
    write_all_timeout(stream, line.as_bytes()).await?;
    flush_timeout(stream).await
}

async fn write_named_sse(
    stream: &mut TcpStream,
    event: &str,
    payload: &Value,
) -> std::io::Result<()> {
    let chunk = format!("event: {event}\ndata: {payload}\n\n");
    write_all_timeout(stream, chunk.as_bytes()).await?;
    flush_timeout(stream).await
}
