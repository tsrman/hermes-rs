//! Slack Socket Mode gateway adapter for `hsr gateway run`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use hermes_runtime::config::SlackSettings;
use hermes_runtime::mcp::McpPool;
use hermes_runtime::slack::{
    resolve_home_channel, run_slack_socket_mode_loop, save_home_channel, SlackClient,
    SlackIncomingMessage,
};
use hermes_runtime::turn::{ApprovalAction, ApprovalDecision, ApprovalRequest, TurnHistory};
use tokio::sync::{Notify, Semaphore};

use crate::chat::{self, GatewayTurnStatus};
use crate::gateway::{write_session_link, SessionEntry, SessionStore};

const MAX_CONCURRENT_SLACK_TURNS: usize = 10;

#[derive(Clone)]
struct SlackState {
    home: Option<PathBuf>,
    root: PathBuf,
    settings: SlackSettings,
    client: SlackClient,
    bot_user_id: String,
    mcp_pool: Arc<McpPool>,
    sessions: Arc<StdMutex<SessionStore>>,
    active_turns: Arc<StdMutex<HashMap<String, Arc<AtomicBool>>>>,
    run_semaphore: Arc<Semaphore>,
}

pub(crate) async fn serve_slack(
    home: Option<PathBuf>,
    root: PathBuf,
    settings: SlackSettings,
    mcp_pool: Arc<McpPool>,
    shutdown: Arc<Notify>,
) -> Result<(), String> {
    let app_token = settings
        .app_token
        .clone()
        .ok_or_else(|| "Slack Socket Mode requires SLACK_APP_TOKEN (xapp-...)".to_owned())?;
    let client = SlackClient::from_settings(&settings)?;
    let (bot_user_id, bot_name) = client.auth_test().await?;
    eprintln!("Hermes Slack gateway connected as @{bot_name} ({bot_user_id})");

    let state = SlackState {
        home: home.clone(),
        root,
        settings,
        client: client.clone(),
        bot_user_id,
        mcp_pool,
        sessions: Arc::new(StdMutex::new(SessionStore::from_profile(home.as_deref()))),
        active_turns: Arc::new(StdMutex::new(HashMap::new())),
        run_semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_SLACK_TURNS)),
    };

    let ev_state = state.clone();
    let res = run_slack_socket_mode_loop(&client, &app_token, Arc::clone(&shutdown), move |msg| {
        let st = ev_state.clone();
        tokio::spawn(async move {
            handle_slack_message(st, msg).await;
        });
    })
    .await;

    let turns = state.active_turns.lock().unwrap_or_else(|p| p.into_inner());
    for cancel in turns.values() {
        cancel.store(true, Ordering::SeqCst);
    }
    res
}

async fn handle_slack_message(state: SlackState, msg: SlackIncomingMessage) {
    if msg.user == state.bot_user_id {
        return;
    }
    let user_id = msg.user.clone();
    let channel = msg.channel.clone();
    let is_dm = msg.channel_type == "im";
    let reply_thread = if is_dm {
        msg.thread_ts.clone()
    } else {
        Some(msg.thread_ts.clone().unwrap_or_else(|| msg.ts.clone()))
    };
    let raw = msg.text.trim();
    if raw.is_empty() {
        return;
    }

    if raw.eq_ignore_ascii_case("!whoami") || raw.eq_ignore_ascii_case("/whoami") {
        let role = if state.settings.is_user_admin(&user_id) {
            "admin"
        } else if state.settings.is_user_allowed(&user_id) {
            "user"
        } else {
            "unauthorized"
        };
        let reply = format!("User ID: `{user_id}`\nChannel ID: `{channel}`\nRole: *{role}*");
        let _ = state
            .client
            .post_chunked_message(&channel, &reply, reply_thread.as_deref())
            .await;
        return;
    }

    if !state.settings.is_user_allowed(&user_id) {
        if is_dm {
            let notice = format!(
                "Unauthorized. Add your Slack user ID (`{user_id}`) to `SLACK_ALLOWED_USERS`."
            );
            let _ = state
                .client
                .post_chunked_message(&channel, &notice, reply_thread.as_deref())
                .await;
        }
        return;
    }

    let mut prompt = raw.to_owned();
    let mention = format!("<@{}>", state.bot_user_id);
    if !is_dm
        && state.settings.require_mention
        && !state.settings.free_response_channels.contains(&channel)
        && !msg.is_app_mention
        && !prompt.contains(&mention)
    {
        return;
    }
    prompt = prompt.replace(&mention, "").trim().to_owned();

    let session_key = match reply_thread.as_deref() {
        Some(ts) => format!("sl:{channel}:{ts}"),
        None => format!("sl:{channel}"),
    };
    if let Some(cmd_reply) = handle_slack_command(&state, &user_id, &channel, &session_key, &prompt)
    {
        let _ = state
            .client
            .post_chunked_message(&channel, &cmd_reply, reply_thread.as_deref())
            .await;
        return;
    }
    if prompt.is_empty() {
        return;
    }

    let session = {
        let mut sessions = state.sessions.lock().unwrap_or_else(|p| p.into_inner());
        sessions.get_or_create(&session_key)
    };
    run_slack_turn(state, session, session_key, channel, reply_thread, prompt).await;
}

fn handle_slack_command(
    state: &SlackState,
    user_id: &str,
    channel: &str,
    session_key: &str,
    raw: &str,
) -> Option<String> {
    let trimmed = raw.trim();
    let cmd = trimmed
        .strip_prefix('!')
        .or_else(|| trimmed.strip_prefix('/'))?
        .split_whitespace()
        .next()?
        .to_ascii_lowercase();
    let reply = match cmd.as_str() {
        "help" => "*Hermes Agent (Slack Gateway)*\nCommands: `!help`, `!whoami`, `!new`, `!reset`, `!stop`, `!status`, `!sethome`".to_owned(),
        "new" | "reset" => {
            if let Some(c) = state.active_turns.lock().unwrap_or_else(|p| p.into_inner()).get(session_key) {
                c.store(true, Ordering::SeqCst);
            }
            {
                let mut sessions = state.sessions.lock().unwrap_or_else(|p| p.into_inner());
                let entry = sessions.get_or_create(session_key);
                let mut guard = entry.state.lock().unwrap_or_else(|p| p.into_inner());
                guard.history = TurnHistory::default();
                guard.db_session_id = None;
                guard.caller_compaction = None;
            }
            "Started a fresh session for this thread.".to_owned()
        }
        "stop" => {
            if let Some(c) = state.active_turns.lock().unwrap_or_else(|p| p.into_inner()).get(session_key) {
                c.store(true, Ordering::SeqCst);
                "Stopping active turn...".to_owned()
            } else {
                "No active turn in this thread.".to_owned()
            }
        }
        "status" => {
            let running = state
                .active_turns
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .contains_key(session_key);
            let home_ch = resolve_home_channel(state.home.as_deref(), &state.settings)
                .unwrap_or_else(|| "(not set)".to_owned());
            format!(
                "Status: *{}*\nHome channel: `{home_ch}`",
                if running { "running" } else { "idle" }
            )
        }
        "sethome" => {
            if !state.settings.is_user_admin(user_id) {
                "Only admins can set the home channel.".to_owned()
            } else if let Some(home) = state.home.as_deref() {
                match save_home_channel(home, channel) {
                    Ok(()) => format!("Home channel set to `{channel}` for `--deliver slack`."),
                    Err(e) => format!("Failed saving home channel: {e}"),
                }
            } else {
                "No profile directory available.".to_owned()
            }
        }
        _ => return None,
    };
    Some(reply)
}

async fn run_slack_turn(
    state: SlackState,
    session: Arc<SessionEntry>,
    session_key: String,
    channel: String,
    reply_thread: Option<String>,
    input: String,
) {
    let _guard = session.lock.lock().await;
    let Ok(_permit) = state.run_semaphore.acquire().await else {
        return;
    };
    let cancel = Arc::new(AtomicBool::new(false));
    state
        .active_turns
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(session_key.clone(), Arc::clone(&cancel));

    let request = match chat::prepare_platform_request(
        state.home.as_deref(),
        &state.root,
        "slack",
        input,
        session_key.clone(),
        None,
        None,
    ) {
        Ok(r) => r,
        Err(err) => {
            state
                .active_turns
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&session_key);
            let _ = state
                .client
                .post_chunked_message(&channel, &format!("Error: {err}"), reply_thread.as_deref())
                .await;
            return;
        }
    };

    let (mut history, mut db_session_id, mut caller_compaction) = {
        let g = session.state.lock().unwrap_or_else(|p| p.into_inner());
        (
            g.history.clone(),
            g.db_session_id.clone(),
            g.caller_compaction.clone(),
        )
    };

    let res = chat::run_gateway_turn(
        state.home.as_deref(),
        request,
        &mut history,
        &mut db_session_id,
        &mut caller_compaction,
        None,
        state.mcp_pool.as_ref(),
        cancel.as_ref(),
        |_| {},
        |req: ApprovalRequest| async move {
            match req.action {
                ApprovalAction::Clarify => ApprovalDecision::Unavailable,
                _ => ApprovalDecision::Denied,
            }
        },
    )
    .await;

    state
        .active_turns
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(&session_key);

    if let (Some(home), Some(db_id)) = (state.home.as_deref(), db_session_id.clone()) {
        let links = home.join("cache").join("gateway_sessions");
        let sk = session_key.clone();
        let _ = tokio::task::spawn_blocking(move || write_session_link(&links, &sk, &db_id)).await;
    }
    {
        let mut g = session.state.lock().unwrap_or_else(|p| p.into_inner());
        g.history = history;
        g.db_session_id = db_session_id;
        g.caller_compaction = caller_compaction;
    }

    let reply_text = match res {
        Ok(r) => match r.status {
            GatewayTurnStatus::Completed => r.output,
            GatewayTurnStatus::Interrupted => "(Stopped)".to_owned(),
            GatewayTurnStatus::Failed(e) => format!("Error: {e}"),
        },
        Err(e) => format!("Error: {e}"),
    };
    let _ = state
        .client
        .post_chunked_message(&channel, &reply_text, reply_thread.as_deref())
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use hermes_runtime::discord::tokio_tungstenite;
    use hermes_runtime::discord::tokio_tungstenite::tungstenite::Message as WsMessage;
    use serde_json::{json, Value};
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn slack_socket_mode_ack_mention_sethome_and_cron_delivery() {
        let llm_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let llm_addr = llm_listener.local_addr().unwrap();
        let llm_task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = llm_listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut reader = BufReader::new(&mut stream);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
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
                    let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    let last = req["messages"]
                        .as_array()
                        .and_then(|a| a.iter().rev().find(|m| m["role"] == "user"))
                        .and_then(|m| m["content"].as_str())
                        .unwrap_or("");
                    let sse = format!(
                        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                        json!({"choices": [{"index": 0, "delta": {"role": "assistant", "content": format!("SlackReply: {last}")}, "finish_reason": null}]}),
                        json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]})
                    );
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

        let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_addr = ws_listener.local_addr().unwrap();
        let acked = Arc::new(StdMutex::new(Vec::<String>::new()));
        let acked_srv = Arc::clone(&acked);
        let ws_task = tokio::spawn(async move {
            let (stream, _) = ws_listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            ws.send(WsMessage::Text(
                json!({
                    "envelope_id": "env-1",
                    "type": "events_api",
                    "payload": {
                        "event": {
                            "type": "app_mention",
                            "channel": "C999001",
                            "user": "UADMIN1",
                            "text": "<@UBOT1> !sethome",
                            "ts": "1700000001.000100"
                        }
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
            if let Some(Ok(WsMessage::Text(t))) = ws.next().await {
                if let Ok(v) = serde_json::from_str::<Value>(&t) {
                    if let Some(eid) = v["envelope_id"].as_str() {
                        acked_srv.lock().unwrap().push(eid.to_owned());
                    }
                }
            }
            ws.send(WsMessage::Text(
                json!({
                    "envelope_id": "env-2",
                    "type": "events_api",
                    "payload": {
                        "event": {
                            "type": "app_mention",
                            "channel": "C999001",
                            "user": "UADMIN1",
                            "text": "<@UBOT1> hello slack",
                            "ts": "1700000002.000100"
                        }
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
            if let Some(Ok(WsMessage::Text(t))) = ws.next().await {
                if let Ok(v) = serde_json::from_str::<Value>(&t) {
                    if let Some(eid) = v["envelope_id"].as_str() {
                        acked_srv.lock().unwrap().push(eid.to_owned());
                    }
                }
            }
            tokio::time::sleep(Duration::from_secs(30)).await;
        });

        let api_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api_addr = api_listener.local_addr().unwrap();
        let posted = Arc::new(StdMutex::new(Vec::<Value>::new()));
        let posted_srv = Arc::clone(&posted);
        let ws_url_str = format!("ws://{ws_addr}");
        let api_task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = api_listener.accept().await else {
                    break;
                };
                let p = Arc::clone(&posted_srv);
                let ws_u = ws_url_str.clone();
                tokio::spawn(async move {
                    let mut reader = BufReader::new(&mut stream);
                    let mut req_line = String::new();
                    if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let path = req_line.split_whitespace().nth(1).unwrap_or("").to_owned();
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
                    let val: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    let reply = if path.ends_with("/auth.test") {
                        json!({"ok": true, "user_id": "UBOT1", "user": "hermes_slack"})
                    } else if path.ends_with("/apps.connections.open") {
                        json!({"ok": true, "url": ws_u})
                    } else if path.ends_with("/chat.postMessage") {
                        p.lock().unwrap().push(val);
                        json!({"ok": true, "ts": "1700000099.000100"})
                    } else {
                        json!({"ok": true})
                    };
                    let body_bytes = serde_json::to_vec(&reply).unwrap();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body_bytes.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.write_all(&body_bytes).await;
                    let _ = stream.flush().await;
                });
            }
        });

        let tmp = std::env::temp_dir().join(format!(
            "hsr-sl-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(
            tmp.join("config.yaml"),
            format!(
                "model:\n  default: mock-model\n  base_url: http://{llm_addr}/v1\n  api_key: dummy\n"
            ),
        )
        .unwrap();

        let sl_settings = SlackSettings {
            enabled: true,
            enabled_explicit: Some(true),
            bot_token: Some("xoxb-test".to_owned()),
            app_token: Some("xapp-test".to_owned()),
            allowed_users: vec!["UADMIN1".to_owned()],
            admin_users: vec!["UADMIN1".to_owned()],
            allow_all_users: false,
            home_channel: None,
            require_mention: true,
            free_response_channels: Vec::new(),
            api_base_url: format!("http://{api_addr}/api"),
        };

        let shutdown = Arc::new(Notify::new());
        let bot = tokio::spawn(serve_slack(
            Some(tmp.clone()),
            tmp.clone(),
            sl_settings.clone(),
            Arc::new(McpPool::new()),
            Arc::clone(&shutdown),
        ));

        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while std::time::Instant::now() < deadline {
            if posted.lock().unwrap().len() >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        shutdown.notify_waiters();
        let _ = tokio::time::timeout(Duration::from_secs(10), bot).await;

        assert_eq!(*acked.lock().unwrap(), vec!["env-1", "env-2"]);
        let msgs = posted.lock().unwrap().clone();
        assert!(
            msgs.iter()
                .any(|v| v["text"].as_str().unwrap_or("").contains("C999001")),
            "expected !sethome reply: {msgs:?}"
        );
        assert!(
            msgs.iter().any(|v| v["text"]
                .as_str()
                .unwrap_or("")
                .contains("SlackReply: hello slack")),
            "expected agent reply: {msgs:?}"
        );

        let delivered = hermes_runtime::slack::deliver_cron_message(
            Some(&tmp),
            &sl_settings,
            "slack",
            "Slack cron OK",
        )
        .await
        .unwrap();
        assert!(delivered.contains("C999001"), "{delivered}");

        ws_task.abort();
        api_task.abort();
        llm_task.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
