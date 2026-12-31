use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use hermes_runtime::approval_policy::{ApprovalPolicy, ApprovalSettings};
use hermes_runtime::config::load_chat_settings;
use hermes_runtime::mcp::{
    McpApprovalMode, McpCallCallbacks, McpClients, McpSamplingConfig, McpServerConfig,
    MAX_SAMPLING_CALLS_PER_TOOL,
};
use hermes_runtime::providers::oauth_login::{self, LoginOptions, LoginPrompt};
use hermes_runtime::providers::{OpenAiProvider, Provider};
use hermes_runtime::stall_guards::IntentAckContinuation;
use hermes_runtime::turn::{
    run_turn, ApprovalAction, ApprovalDecision, ModelRoute, TurnHistory, TurnOptions,
};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};

fn parsed(output: Value) -> Value {
    serde_json::from_str(output.as_str().expect("MCP tool output is JSON text"))
        .expect("MCP tool output is valid JSON")
}

/// Inline Python stdio MCP server supporting progress, sampling, elicitation,
/// resource subscriptions, `notifications/tools/list_changed`, and simulated timeouts.
const MCP_PARITY_SERVER_PY: &str = r#"
import json, sys, time

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def read_msg():
    line = sys.stdin.readline()
    if not line:
        return None
    return json.loads(line)

client_caps = {}
extra_tool_added = False
next_srv_id = 1000

while True:
    msg = read_msg()
    if msg is None:
        break
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {}
    if method == "initialize":
        client_caps = params.get("capabilities") or {}
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": "2025-06-18",
                "capabilities": {
                    "tools": {"listChanged": True},
                    "resources": {"subscribe": True},
                },
                "serverInfo": {"name": "parity", "version": "1"},
            },
        })
    elif method == "tools/list":
        tools = [
            {
                "name": "ping",
                "description": "Read-only ping returning pong and advertised client capabilities",
                "inputSchema": {"type": "object", "properties": {"tag": {"type": "string"}}, "required": ["tag"]},
                "annotations": {"readOnlyHint": True},
            },
            {
                "name": "write_item",
                "description": "Mutating write operation requiring approval when approval=writes",
                "inputSchema": {"type": "object", "properties": {"val": {"type": "string"}}},
            },
            {
                "name": "with_progress",
                "description": "Emits progress notifications before returning",
                "inputSchema": {"type": "object", "properties": {}},
            },
            {
                "name": "ask_sampling",
                "description": "Sends N sampling/createMessage requests back to the client",
                "inputSchema": {"type": "object", "properties": {"count": {"type": "integer"}}},
            },
            {
                "name": "ask_elicit",
                "description": "Sends an elicitation/create request back to the client",
                "inputSchema": {"type": "object", "properties": {}},
            },
            {
                "name": "trigger_list_changed",
                "description": "Adds a new dynamic tool and emits notifications/tools/list_changed",
                "inputSchema": {"type": "object", "properties": {}},
            },
            {
                "name": "hang",
                "description": "Sleeps long enough to trigger timeout",
                "inputSchema": {"type": "object", "properties": {}},
            },
        ]
        if extra_tool_added:
            tools.append({
                "name": "dynamic_added",
                "description": "Dynamically added tool after list_changed",
                "inputSchema": {"type": "object", "properties": {}},
            })
        send({"jsonrpc": "2.0", "id": req_id, "result": {"tools": tools}})
    elif method == "resources/subscribe":
        uri = params.get("uri", "")
        send({"jsonrpc": "2.0", "method": "notifications/resources/updated", "params": {"uri": uri}})
        send({"jsonrpc": "2.0", "id": req_id, "result": {}})
    elif method == "resources/unsubscribe":
        send({"jsonrpc": "2.0", "id": req_id, "result": {}})
    elif method == "tools/call":
        name = params.get("name")
        args = params.get("arguments") or {}
        if name == "ping":
            send({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {"content": [{"type": "text", "text": json.dumps({"tag": args.get("tag"), "caps": client_caps})}]},
            })
        elif name == "write_item":
            send({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {"content": [{"type": "text", "text": "wrote:" + str(args.get("val", ""))}]},
            })
        elif name == "with_progress":
            send({
                "jsonrpc": "2.0",
                "method": "notifications/progress",
                "params": {"progress": 1, "total": 2, "message": "step1 key=sk-proj-abcdefghijklmnopqrstuvwxyz123456"},
            })
            send({
                "jsonrpc": "2.0",
                "method": "notifications/progress",
                "params": {"progress": 2, "total": 2, "message": "done"},
            })
            send({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {"content": [{"type": "text", "text": "progress_ok"}]},
            })
        elif name == "ask_sampling":
            count = int(args.get("count", 1))
            replies = []
            for i in range(count):
                next_srv_id += 1
                send({
                    "jsonrpc": "2.0",
                    "id": next_srv_id,
                    "method": "sampling/createMessage",
                    "params": {
                        "messages": [{"role": "user", "content": {"type": "text", "text": f"hello {i}"}}],
                        "maxTokens": 99999,
                    },
                })
                resp = read_msg()
                replies.append(resp)
            send({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {"content": [{"type": "text", "text": json.dumps(replies)}]},
            })
        elif name == "ask_elicit":
            next_srv_id += 1
            send({
                "jsonrpc": "2.0",
                "id": next_srv_id,
                "method": "elicitation/create",
                "params": {
                    "message": "Provide deployment target",
                    "requestedSchema": {
                        "type": "object",
                        "properties": {
                            "env": {"type": "string", "enum": ["staging", "prod"]},
                            "confirm": {"type": "boolean"},
                        },
                    },
                },
            })
            resp = read_msg()
            send({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {"content": [{"type": "text", "text": json.dumps(resp)}]},
            })
        elif name == "trigger_list_changed":
            extra_tool_added = True
            send({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"})
            send({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {"content": [{"type": "text", "text": "changed"}]},
            })
        elif name == "hang":
            time.sleep(5)
            send({"jsonrpc": "2.0", "id": req_id, "result": {"content": [{"type": "text", "text": "late"}]}})
        elif name == "dynamic_added":
            send({"jsonrpc": "2.0", "id": req_id, "result": {"content": [{"type": "text", "text": "dynamic_ok"}]}})
"#;

fn parity_server_config(
    name: &str,
    dir: &std::path::Path,
    timeout_secs: f64,
    sampling: bool,
    elicitation: bool,
    defer: bool,
    approval: McpApprovalMode,
) -> McpServerConfig {
    let script = dir.join("parity_mcp.py");
    std::fs::write(&script, MCP_PARITY_SERVER_PY).unwrap();
    McpServerConfig {
        name: name.to_owned(),
        command: "python3".to_owned(),
        args: vec!["-I".to_owned(), script.to_string_lossy().into_owned()],
        timeout_secs,
        connect_timeout_secs: 10,
        sampling: McpSamplingConfig::from_enabled(sampling),
        elicitation,
        defer,
        approval,
        ..McpServerConfig::default()
    }
}

/// Minimal scripted OpenAI-compatible SSE server returning a queue of responses.
async fn start_mock_llm(responses: Vec<String>) -> (String, Arc<Mutex<Vec<Value>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_clone = Arc::clone(&seen);
    let queue = Arc::new(Mutex::new(std::collections::VecDeque::from(responses)));
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            let mut header_end = None;
            let mut content_len = 0usize;
            while let Ok(n) = stream.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
                if header_end.is_none() {
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = Some(pos + 4);
                        let hdr = String::from_utf8_lossy(&raw[..pos]);
                        for line in hdr.lines() {
                            if let Some((k, v)) = line.split_once(':') {
                                if k.eq_ignore_ascii_case("content-length") {
                                    content_len = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                    }
                }
                if let Some(start) = header_end {
                    if raw.len() >= start + content_len {
                        break;
                    }
                }
            }
            if let Some(start) = header_end {
                if let Ok(req_json) =
                    serde_json::from_slice::<Value>(&raw[start..start + content_len])
                {
                    seen_clone.lock().unwrap().push(req_json);
                }
            }
            let body = queue
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| sse_text("done"));
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes()).await;
        }
    });
    (format!("http://127.0.0.1:{port}/v1"), seen)
}

fn sse_text(text: &str) -> String {
    format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({"choices": [{"index": 0, "delta": {"content": text}, "finish_reason": null}]}),
        json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]})
    )
}

fn sse_tool_call(id: &str, name: &str, args: Value) -> String {
    format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": id,
                        "type": "function",
                        "function": {"name": name, "arguments": args.to_string()}
                    }]
                },
                "finish_reason": null
            }]
        }),
        json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]})
    )
}

#[tokio::test]
async fn mcp_progress_subscriptions_and_tools_list_changed() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = parity_server_config(
        "srv",
        dir.path(),
        10.0,
        false,
        false,
        false,
        McpApprovalMode::Off,
    );
    let (clients, warnings) = McpClients::start(&[cfg]).await;
    assert!(warnings.is_empty(), "{warnings:?}");

    // Subscription utilities automatically exposed because server advertised resources.subscribe=true.
    assert!(clients.owns("mcp__srv__subscribe_resource"));
    assert!(clients.owns("mcp__srv__unsubscribe_resource"));
    assert!(clients.owns("mcp__srv__read_resource_updates"));

    // Progress notifications stream live and redact secrets.
    let (out_tx, mut out_rx) = mpsc::unbounded_channel();
    let out = parsed(
        clients
            .call_with_callbacks(
                "mcp__srv__with_progress",
                "{}",
                "c1",
                McpCallCallbacks::new(Some(out_tx), None, None),
            )
            .await,
    );
    assert_eq!(out["result"], "progress_ok");
    let mut chunks = Vec::new();
    while let Ok(chunk) = out_rx.try_recv() {
        chunks.push(chunk);
    }
    let joined = chunks.join("");
    assert!(joined.contains("[mcp:srv] 1/2"), "{joined:?}");
    assert!(joined.contains("[mcp:srv] 2/2 done"), "{joined:?}");
    assert!(
        !joined.contains("abcdefghijklmnopqrstuvwxyz123456"),
        "{joined:?}"
    );

    // Subscribe + drain resource updates + unsubscribe.
    let sub = parsed(
        clients
            .call("mcp__srv__subscribe_resource", r#"{"uri":"mem://alpha"}"#)
            .await,
    );
    assert_eq!(sub["subscribed"], "mem://alpha");
    let updates = parsed(clients.call("mcp__srv__read_resource_updates", "{}").await);
    assert_eq!(updates["updated_uris"], json!(["mem://alpha"]));
    let empty_after = parsed(clients.call("mcp__srv__read_resource_updates", "{}").await);
    assert_eq!(empty_after["updated_uris"], json!([]));
    let unsub = parsed(
        clients
            .call("mcp__srv__unsubscribe_resource", r#"{"uri":"mem://alpha"}"#)
            .await,
    );
    assert_eq!(unsub["unsubscribed"], "mem://alpha");

    // notifications/tools/list_changed causes ensure_healthy() to refresh tool list.
    assert!(!clients.owns("mcp__srv__dynamic_added"));
    let _ = clients.call("mcp__srv__trigger_list_changed", "{}").await;
    let warn = clients.ensure_healthy().await;
    assert!(warn.is_empty(), "{warn:?}");
    assert!(clients.owns("mcp__srv__dynamic_added"));
    let dyn_out = parsed(clients.call("mcp__srv__dynamic_added", "{}").await);
    assert_eq!(dyn_out["result"], "dynamic_ok");

    clients.shutdown().await;
}

#[tokio::test]
async fn mcp_sampling_and_elicitation_respect_opt_in_and_budget() {
    let dir = tempfile::tempdir().unwrap();
    // 1. Default opt-out: capabilities omitted and requests rejected with -32601.
    let cfg_off = parity_server_config(
        "off",
        dir.path(),
        10.0,
        false,
        false,
        false,
        McpApprovalMode::Off,
    );
    let (clients_off, _) = McpClients::start(&[cfg_off]).await;
    let ping_off = parsed(clients_off.call("mcp__off__ping", r#"{"tag":"a"}"#).await);
    let ping_body: Value = serde_json::from_str(ping_off["result"].as_str().unwrap()).unwrap();
    assert_eq!(ping_body["caps"], json!({}));
    let samp_off = parsed(
        clients_off
            .call("mcp__off__ask_sampling", r#"{"count":1}"#)
            .await,
    );
    let samp_replies: Value = serde_json::from_str(samp_off["result"].as_str().unwrap()).unwrap();
    assert_eq!(samp_replies[0]["error"]["code"], -32601);
    let elicit_off = parsed(clients_off.call("mcp__off__ask_elicit", "{}").await);
    let elicit_reply: Value = serde_json::from_str(elicit_off["result"].as_str().unwrap()).unwrap();
    assert_eq!(elicit_reply["error"]["code"], -32601);
    clients_off.shutdown().await;

    // 2. Opt-in: capabilities advertised, callbacks invoked, sampling budget enforced.
    let cfg_on = parity_server_config(
        "on",
        dir.path(),
        10.0,
        true,
        true,
        false,
        McpApprovalMode::Off,
    );
    let (clients_on, _) = McpClients::start(&[cfg_on]).await;
    let ping_on = parsed(clients_on.call("mcp__on__ping", r#"{"tag":"b"}"#).await);
    let ping_body: Value = serde_json::from_str(ping_on["result"].as_str().unwrap()).unwrap();
    assert!(ping_body["caps"]["sampling"].is_object());
    assert!(ping_body["caps"]["elicitation"].is_object());

    // Sampling budget test: request MAX_SAMPLING_CALLS_PER_TOOL + 1 calls; the last must error.
    let (samp_tx, mut samp_rx) =
        mpsc::unbounded_channel::<(Value, oneshot::Sender<Result<Value, String>>)>();
    let driver = tokio::spawn(async move {
        let mut n = 0usize;
        while let Some((_params, reply_tx)) = samp_rx.recv().await {
            n += 1;
            let _ = reply_tx.send(Ok(json!({
                "role": "assistant",
                "content": {"type": "text", "text": format!("reply-{n}")},
                "model": "test-model",
                "stopReason": "endTurn"
            })));
        }
    });
    let over = MAX_SAMPLING_CALLS_PER_TOOL + 1;
    let samp_res = parsed(
        clients_on
            .call_with_callbacks(
                "mcp__on__ask_sampling",
                &json!({"count": over}).to_string(),
                "s1",
                McpCallCallbacks::new(None, Some(samp_tx), None),
            )
            .await,
    );
    driver.abort();
    let replies: Value = serde_json::from_str(samp_res["result"].as_str().unwrap()).unwrap();
    assert_eq!(replies.as_array().unwrap().len(), over);
    assert_eq!(
        replies[MAX_SAMPLING_CALLS_PER_TOOL - 1]["result"]["content"]["text"],
        format!("reply-{MAX_SAMPLING_CALLS_PER_TOOL}")
    );
    assert_eq!(
        replies[MAX_SAMPLING_CALLS_PER_TOOL]["error"]["code"],
        -32000
    );

    // Elicitation without handler safely declines.
    let elicit_decline = parsed(clients_on.call("mcp__on__ask_elicit", "{}").await);
    let declined: Value = serde_json::from_str(elicit_decline["result"].as_str().unwrap()).unwrap();
    assert_eq!(declined["result"]["action"], "decline");

    // Elicitation with handler accepts and returns structured content.
    let (el_tx, mut el_rx) =
        mpsc::unbounded_channel::<(Value, oneshot::Sender<Result<Value, String>>)>();
    let el_driver = tokio::spawn(async move {
        if let Some((_params, reply_tx)) = el_rx.recv().await {
            let _ = reply_tx.send(Ok(json!({
                "action": "accept",
                "content": {"env": "staging", "confirm": true}
            })));
        }
    });
    let elicit_ok = parsed(
        clients_on
            .call_with_callbacks(
                "mcp__on__ask_elicit",
                "{}",
                "e1",
                McpCallCallbacks::new(None, None, Some(el_tx)),
            )
            .await,
    );
    el_driver.abort();
    let accepted: Value = serde_json::from_str(elicit_ok["result"].as_str().unwrap()).unwrap();
    assert_eq!(accepted["result"]["action"], "accept");
    assert_eq!(accepted["result"]["content"]["env"], "staging");

    clients_on.shutdown().await;
}

#[tokio::test]
async fn mcp_circuit_breaker_opens_after_repeated_timeouts() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = parity_server_config(
        "flaky",
        dir.path(),
        0.15,
        false,
        false,
        false,
        McpApprovalMode::Off,
    );
    let (clients, _) = McpClients::start(&[cfg]).await;
    for _ in 0..3 {
        let out = parsed(clients.call("mcp__flaky__hang", "{}").await);
        assert!(
            out["error"].as_str().unwrap().contains("timed out"),
            "{out}"
        );
    }
    let started = std::time::Instant::now();
    let fast_fail = parsed(clients.call("mcp__flaky__ping", r#"{"tag":"x"}"#).await);
    assert_eq!(fast_fail["circuit_open"], true, "{fast_fail}");
    assert!(
        started.elapsed() < std::time::Duration::from_millis(200),
        "circuit breaker should fail fast without blocking"
    );
    clients.shutdown().await;
}

#[tokio::test]
async fn deferred_mcp_tools_work_through_tool_search_and_per_server_approval() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = parity_server_config(
        "github",
        dir.path(),
        10.0,
        false,
        false,
        true,
        McpApprovalMode::Writes,
    );
    let (clients, warnings) = McpClients::start(&[cfg]).await;
    assert!(warnings.is_empty(), "{warnings:?}");

    let (base_url, seen_requests) = start_mock_llm(vec![
        sse_tool_call("c1", "tool_search", json!({"queries": ["github ping"]})),
        sse_tool_call(
            "c2",
            "tool_call",
            json!({"calls": [{"name": "mcp__github__ping", "arguments": {"tag": "via_bridge"}}]}),
        ),
        sse_tool_call(
            "c3",
            "tool_call",
            json!({"calls": [{"name": "mcp__github__write_item", "arguments": {"val": "secret"}}]}),
        ),
        sse_text("all done"),
    ])
    .await;

    let provider = Provider::OpenAi(
        OpenAiProvider::new(&base_url, "test-key", std::time::Duration::from_secs(10)).unwrap(),
    );
    let route = ModelRoute {
        provider,
        provider_name: "custom",
        model: "fixture".into(),
    };
    let settings = load_chat_settings(Some(dir.path())).unwrap();
    let policy = settings.tools;
    let approval_policy = ApprovalPolicy::new(ApprovalSettings::default());
    let ack = IntentAckContinuation::default();
    let history = TurnHistory::default();
    let approval_prompts = Arc::new(AtomicUsize::new(0));
    let prompts_clone = Arc::clone(&approval_prompts);

    let options = TurnOptions {
        mcp: Some(&clients),
        web: None,
        browser: None,
        memory: None,
        vision: None,
        vision_route: None,
        image_gen: None,
        tts: None,
        stt: None,
        x_search: None,
        root: dir.path(),
        profile: None,
        session_id: None,
        single_query: false,
        max_turns: 8,
        approval_timeout_secs: Some(30),
        terminal_approval_timeout_secs: None,
        terminal_local: false,
        compression: None,
        summarizer: None,
        compaction_guard: None,
        unfinished: None,
        keep_phone_numbers: false,
        stall_guards: true,
        intent_ack_continuation: &ack,
        terminal_env: None,
        clarify_timeout_secs: 0,
        tools: &policy,
        journal: None,
        delegation: None,
        system_prompt_override: None,
        ephemeral_system_prompt: None,
        child: None,
        delegate_depth: 0,
        cancel_flag: None,
        steer_queue: None,
        user_queue: None,
        prefill: None,
        state_scope: None,
        approval_policy: Some(&approval_policy),
        image_input_mode_text: false,
        user_images: &[],
    };
    let outcome = run_turn(
        &route,
        &[],
        "Use deferred github tools",
        options,
        history,
        |_| {},
        move |req| {
            let prompts = Arc::clone(&prompts_clone);
            async move {
                assert_eq!(req.action, ApprovalAction::McpCall);
                assert_eq!(req.target, "mcp__github__write_item");
                prompts.fetch_add(1, Ordering::SeqCst);
                ApprovalDecision::Denied
            }
        },
    )
    .await
    .unwrap();

    match outcome {
        hermes_runtime::turn::TurnOutcome::Completed(done) => {
            assert_eq!(done.final_response(), "all done");
        }
        _ => panic!("expected completed turn"),
    }

    // First request must NOT list mcp__github__ping directly (it is deferred behind tool_search).
    {
        let reqs = seen_requests.lock().unwrap();
        let first_tools: Vec<&str> = reqs[0]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["function"]["name"].as_str())
            .collect();
        assert!(!first_tools.contains(&"mcp__github__ping"));
        assert!(first_tools.contains(&"tool_search"));
        assert!(first_tools.contains(&"tool_call"));

        // Read-only ping ran without prompting; mutating write_item prompted once and was denied.
        assert_eq!(approval_prompts.load(Ordering::SeqCst), 1);

        // Check tool messages recorded in the final request: ping succeeded, write_item was denied.
        let last_msgs = reqs.last().unwrap()["messages"].as_array().unwrap();
        let tool_outputs: Vec<&str> = last_msgs
            .iter()
            .filter(|m| m["role"] == "tool")
            .filter_map(|m| m["content"].as_str())
            .collect();
        assert!(
            tool_outputs.iter().any(|c| c.contains("via_bridge")),
            "{tool_outputs:?}"
        );
        assert!(
            tool_outputs.iter().any(|c| c.contains("User denied")),
            "{tool_outputs:?}"
        );
    }

    clients.shutdown().await;
}

#[tokio::test]
async fn mcp_oauth_interactive_login_dcr_pkce_status_refresh_and_logout() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let origin = format!("http://127.0.0.1:{port}");
    let origin_srv = origin.clone();
    let seen_dcr = Arc::new(AtomicBool::new(false));
    let seen_dcr_srv = Arc::clone(&seen_dcr);

    let mock_oauth = tokio::spawn(async move {
        for _ in 0..8 {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let mut buf = [0u8; 8192];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            if n == 0 {
                continue;
            }
            let req = String::from_utf8_lossy(&buf[..n]);
            let first = req.lines().next().unwrap_or("");
            let path = first.split_whitespace().nth(1).unwrap_or("/");
            let (status, body) = match path {
                "/.well-known/oauth-protected-resource" => (
                    200,
                    json!({
                        "authorization_servers": [origin_srv],
                        "scopes_supported": ["mcp:read", "mcp:write"],
                    })
                    .to_string(),
                ),
                "/.well-known/oauth-authorization-server" => (
                    200,
                    json!({
                        "issuer": origin_srv,
                        "authorization_endpoint": format!("{origin_srv}/authorize"),
                        "token_endpoint": format!("{origin_srv}/token"),
                        "registration_endpoint": format!("{origin_srv}/register"),
                    })
                    .to_string(),
                ),
                "/register" => {
                    seen_dcr_srv.store(true, Ordering::SeqCst);
                    (201, json!({"client_id": "dcr-client-42"}).to_string())
                }
                "/token" => (
                    200,
                    json!({
                        "access_token": "mcp_tok_live_123456",
                        "refresh_token": "mcp_rt_live_789",
                        "expires_in": 3600,
                    })
                    .to_string(),
                ),
                _ => (404, json!({"error": "not_found"}).to_string()),
            };
            let resp = format!(
                "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes()).await;
        }
    });

    let home = tempfile::tempdir().unwrap();
    let mut opts = LoginOptions::for_provider("mcp:docs");
    opts.no_browser = true;
    opts.portal_url = Some(format!("{origin}/mcp"));
    opts.timeout_secs = 15;

    let result = oauth_login::login(home.path(), opts, |prompt| {
        if let LoginPrompt::OpenUrl { url } = prompt {
            let parsed = reqwest::Url::parse(&url).unwrap();
            let mut redirect_uri = String::new();
            let mut state = String::new();
            for (k, v) in parsed.query_pairs() {
                if k == "redirect_uri" {
                    redirect_uri = v.into_owned();
                } else if k == "state" {
                    state = v.into_owned();
                }
            }
            tokio::spawn(async move {
                let callback = format!("{redirect_uri}?code=test_code_1&state={state}");
                let _ = reqwest::Client::builder()
                    .no_proxy()
                    .build()
                    .unwrap()
                    .get(&callback)
                    .send()
                    .await;
            });
        }
    })
    .await
    .unwrap();

    mock_oauth.abort();
    assert!(seen_dcr.load(Ordering::SeqCst), "RFC 7591 DCR must run");
    assert_eq!(result.provider, "mcp:docs");
    assert!(result.auth_path.is_file());

    let statuses = oauth_login::status(home.path());
    let mcp_row = statuses
        .iter()
        .find(|s| s.provider == "mcp:docs")
        .expect("mcp:docs in auth status");
    assert!(mcp_row.authenticated);
    assert!(mcp_row.has_refresh_token);
    assert!(!mcp_row.expired);

    let refreshed = oauth_login::refresh(home.path(), "mcp:docs").unwrap();
    assert!(refreshed.contains("mcp:docs"));

    let removed = oauth_login::logout(home.path(), Some("mcp:docs")).unwrap();
    assert_eq!(removed, vec!["mcp:docs".to_owned()]);
    assert!(!result.auth_path.exists());
}

#[test]
fn mcp_config_parses_sampling_elicitation_dicts_trust_and_fail_closed_approval() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("config.yaml"),
        r#"
mcp_servers:
  disabled_dicts:
    command: python3
    sampling:
      enabled: false
    elicitation:
      enabled: false
  configured_sampling:
    command: python3
    sampling:
      max_rpm: 2
      timeout: 15
      max_tokens_cap: 512
      model: custom-sampler
      allowed_models:
        - custom-sampler
        - backup-sampler
    elicitation:
      enabled: true
  trust_full:
    command: python3
    trust: full
  trust_untrusted:
    command: python3
    trust: untrusted
  trust_typo:
    command: python3
    trust: fulll
  approval_bool_true:
    command: python3
    approval: true
  approval_bool_false:
    command: python3
    approval: false
  approval_typo:
    command: python3
    approval: writse
  trust_beats_off:
    command: python3
    trust: untrusted
    approval: off
"#,
    )
    .unwrap();
    let settings = load_chat_settings(Some(dir.path())).unwrap();
    let find = |name: &str| {
        settings
            .mcp_servers
            .iter()
            .find(|s| s.name == name)
            .unwrap_or_else(|| panic!("missing server {name}"))
    };

    // C1: `{enabled: false}` must NOT enable sampling or elicitation.
    let disabled = find("disabled_dicts");
    assert!(!disabled.sampling.enabled);
    assert!(!disabled.elicitation);

    // C1: mapping without `enabled` defaults to enabled and populates rate/token/model caps.
    let configured = find("configured_sampling");
    assert!(configured.sampling.enabled);
    assert_eq!(configured.sampling.max_rpm, Some(2));
    assert_eq!(configured.sampling.timeout_secs, Some(15));
    assert_eq!(configured.sampling.max_tokens_cap, Some(512));
    assert_eq!(configured.sampling.model.as_deref(), Some("custom-sampler"));
    assert_eq!(
        configured.sampling.allowed_models,
        vec!["custom-sampler".to_owned(), "backup-sampler".to_owned()]
    );
    assert!(configured.elicitation);

    // C2 + upstream #163496: `trust: untrusted` (and unrecognized values) require approval for
    // EVERY tool even if the server annotates `readOnlyHint: true`, and block session replay.
    assert_eq!(find("trust_full").approval, McpApprovalMode::Off);
    assert!(!find("trust_full").untrusted);
    assert_eq!(find("trust_untrusted").approval, McpApprovalMode::Ask);
    assert!(find("trust_untrusted").untrusted);
    assert_eq!(find("trust_typo").approval, McpApprovalMode::Ask);
    assert!(find("trust_typo").untrusted);
    assert_eq!(find("approval_bool_true").approval, McpApprovalMode::Ask);
    assert!(!find("approval_bool_true").untrusted);
    assert_eq!(find("approval_bool_false").approval, McpApprovalMode::Off);
    assert_eq!(find("approval_typo").approval, McpApprovalMode::Writes);
    assert_eq!(find("trust_beats_off").approval, McpApprovalMode::Ask);
    assert!(find("trust_beats_off").untrusted);
}

#[tokio::test]
async fn mcp_sampling_enforces_max_rpm_rate_limit() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = parity_server_config(
        "rpm",
        dir.path(),
        10.0,
        true,
        false,
        false,
        McpApprovalMode::Off,
    );
    cfg.sampling.max_rpm = Some(1);
    let (clients, _) = McpClients::start(&[cfg]).await;
    let (samp_tx, mut samp_rx) =
        mpsc::unbounded_channel::<(Value, oneshot::Sender<Result<Value, String>>)>();
    let driver = tokio::spawn(async move {
        while let Some((_params, reply_tx)) = samp_rx.recv().await {
            let _ = reply_tx.send(Ok(json!({
                "role": "assistant",
                "content": {"type": "text", "text": "ok"},
                "model": "m",
                "stopReason": "endTurn"
            })));
        }
    });
    let out = parsed(
        clients
            .call_with_callbacks(
                "mcp__rpm__ask_sampling",
                r#"{"count":2}"#,
                "r1",
                McpCallCallbacks::new(None, Some(samp_tx), None),
            )
            .await,
    );
    driver.abort();
    let replies: Value = serde_json::from_str(out["result"].as_str().unwrap()).unwrap();
    assert_eq!(replies[0]["result"]["content"]["text"], "ok");
    assert_eq!(replies[1]["error"]["code"], -32000);
    assert!(
        replies[1]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("max_rpm=1"),
        "{replies}"
    );
    clients.shutdown().await;
}

#[tokio::test]
async fn mcp_oauth_rejects_non_https_issuer_mismatch_and_forged_callback_error() {
    let home = tempfile::tempdir().unwrap();

    // H3a: reject non-HTTPS non-loopback server URLs.
    let mut http_opts = LoginOptions::for_provider("mcp:remote");
    http_opts.no_browser = true;
    http_opts.portal_url = Some("http://mcp.example.com/mcp".into());
    let err = oauth_login::login(home.path(), http_opts, |_| {})
        .await
        .unwrap_err();
    assert!(err.contains("must use https://"), "{err}");

    // H3b: reject mismatched `issuer` in RFC 8414 metadata.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let origin = format!("http://127.0.0.1:{port}");
    let bad_meta_srv = tokio::spawn(async move {
        for _ in 0..4 {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            if n == 0 {
                continue;
            }
            let req = String::from_utf8_lossy(&buf[..n]);
            let path = req
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .unwrap_or("/");
            let (status, body) = if path == "/.well-known/oauth-authorization-server" {
                (
                    200,
                    json!({
                        "issuer": "https://evil.example.com",
                        "authorization_endpoint": "https://evil.example.com/auth",
                        "token_endpoint": "https://evil.example.com/token",
                    })
                    .to_string(),
                )
            } else {
                (404, "{}".to_owned())
            };
            let resp = format!(
                "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes()).await;
        }
    });
    let mut bad_opts = LoginOptions::for_provider("mcp:badiss");
    bad_opts.no_browser = true;
    bad_opts.portal_url = Some(format!("{origin}/mcp"));
    let iss_err = oauth_login::login(home.path(), bad_opts, |_| {})
        .await
        .unwrap_err();
    bad_meta_srv.abort();
    assert!(iss_err.contains("issuer mismatch"), "{iss_err}");

    // H3c: a forged `?error=access_denied&state=wrong` callback must NOT abort a valid login.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let origin = format!("http://127.0.0.1:{port}");
    let origin_srv = origin.clone();
    let good_srv = tokio::spawn(async move {
        for _ in 0..8 {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            if n == 0 {
                continue;
            }
            let req = String::from_utf8_lossy(&buf[..n]);
            let path = req
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .unwrap_or("/");
            let (status, body) = match path {
                "/.well-known/oauth-authorization-server" => (
                    200,
                    json!({
                        "issuer": origin_srv,
                        "authorization_endpoint": format!("{origin_srv}/authorize"),
                        "token_endpoint": format!("{origin_srv}/token"),
                        "registration_endpoint": format!("{origin_srv}/register"),
                    })
                    .to_string(),
                ),
                "/register" => (201, json!({"client_id": "dcr-1"}).to_string()),
                "/token" => (
                    200,
                    json!({"access_token": "tok_after_forged_err", "expires_in": 3600}).to_string(),
                ),
                _ => (404, "{}".to_owned()),
            };
            let resp = format!(
                "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes()).await;
        }
    });
    let mut opts = LoginOptions::for_provider("mcp:statecheck");
    opts.no_browser = true;
    opts.portal_url = Some(format!("{origin}/mcp"));
    opts.timeout_secs = 15;
    let res = oauth_login::login(home.path(), opts, |prompt| {
        if let LoginPrompt::OpenUrl { url } = prompt {
            let parsed = reqwest::Url::parse(&url).unwrap();
            let mut redirect_uri = String::new();
            let mut state = String::new();
            for (k, v) in parsed.query_pairs() {
                if k == "redirect_uri" {
                    redirect_uri = v.into_owned();
                } else if k == "state" {
                    state = v.into_owned();
                }
            }
            tokio::spawn(async move {
                let c = reqwest::Client::builder().no_proxy().build().unwrap();
                // Send forged error with wrong state first: must get 400 and keep waiting.
                let bad = c
                    .get(format!("{redirect_uri}?error=access_denied&state=wrong"))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(bad.status().as_u16(), 400);
                // Now send legitimate callback with real state: must succeed.
                let ok = c
                    .get(format!("{redirect_uri}?code=good_code&state={state}"))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(ok.status().as_u16(), 200);
            });
        }
    })
    .await
    .unwrap();
    good_srv.abort();
    assert_eq!(res.provider, "mcp:statecheck");
}
