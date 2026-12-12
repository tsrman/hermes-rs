//! Discord Bot Gateway v10 adapter for `hsr gateway run`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use hermes_runtime::config::DiscordSettings;
use hermes_runtime::discord::{
    resolve_home_channel, run_discord_gateway_loop, save_home_channel, DiscordClient,
    DiscordGatewayEvent, DiscordMessage, DISCORD_DEFAULT_INTENTS,
};
use hermes_runtime::mcp::McpPool;
use hermes_runtime::turn::{ApprovalAction, ApprovalDecision, ApprovalRequest, TurnHistory};
use tokio::sync::{Notify, Semaphore};

use crate::chat::{self, GatewayTurnStatus};
use crate::gateway::{write_session_link, SessionEntry, SessionStore};

const MAX_CONCURRENT_DISCORD_TURNS: usize = 10;

#[derive(Clone)]
struct DiscordState {
    home: Option<PathBuf>,
    root: PathBuf,
    settings: DiscordSettings,
    client: DiscordClient,
    bot_id: Arc<StdMutex<String>>,
    mcp_pool: Arc<McpPool>,
    sessions: Arc<StdMutex<SessionStore>>,
    active_turns: Arc<StdMutex<HashMap<String, Arc<AtomicBool>>>>,
    run_semaphore: Arc<Semaphore>,
}

pub(crate) async fn serve_discord(
    home: Option<PathBuf>,
    root: PathBuf,
    settings: DiscordSettings,
    mcp_pool: Arc<McpPool>,
    shutdown: Arc<Notify>,
) -> Result<(), String> {
    let client = DiscordClient::from_settings(&settings)?;
    let ws_url = match settings.gateway_url.as_deref() {
        Some(url) => url.to_owned(),
        None => client.get_gateway_url().await?,
    };
    let state = DiscordState {
        home: home.clone(),
        root,
        settings: settings.clone(),
        client: client.clone(),
        bot_id: Arc::new(StdMutex::new(String::new())),
        mcp_pool,
        sessions: Arc::new(StdMutex::new(SessionStore::from_profile(home.as_deref()))),
        active_turns: Arc::new(StdMutex::new(HashMap::new())),
        run_semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_DISCORD_TURNS)),
    };

    let ev_state = state.clone();
    let res = run_discord_gateway_loop(
        &ws_url,
        client.bot_token(),
        DISCORD_DEFAULT_INTENTS,
        Arc::clone(&shutdown),
        move |event| match event {
            DiscordGatewayEvent::Ready {
                bot_id,
                bot_username,
            } => {
                *ev_state.bot_id.lock().unwrap_or_else(|p| p.into_inner()) = bot_id;
                eprintln!("Hermes Discord gateway connected as @{bot_username}");
            }
            DiscordGatewayEvent::MessageCreate(msg) => {
                let st = ev_state.clone();
                tokio::spawn(async move {
                    handle_discord_message(st, msg).await;
                });
            }
        },
    )
    .await;

    let turns = state.active_turns.lock().unwrap_or_else(|p| p.into_inner());
    for cancel in turns.values() {
        cancel.store(true, Ordering::SeqCst);
    }
    res
}

async fn handle_discord_message(state: DiscordState, msg: DiscordMessage) {
    if msg.author.bot {
        return;
    }
    let user_id = msg.author.id.clone();
    let channel_id = msg.channel_id.clone();
    let is_guild = msg.guild_id.is_some();
    let raw = msg.content.trim();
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
        let reply = format!("User ID: `{user_id}`\nChannel ID: `{channel_id}`\nRole: **{role}**");
        let _ = state
            .client
            .send_chunked_message(&channel_id, &reply, Some(&msg.id))
            .await;
        return;
    }

    if !state.settings.is_user_allowed(&user_id) {
        if !is_guild {
            let notice = format!(
                "Unauthorized. Add your Discord user ID (`{user_id}`) to `DISCORD_ALLOWED_USERS`."
            );
            let _ = state
                .client
                .send_chunked_message(&channel_id, &notice, Some(&msg.id))
                .await;
        }
        return;
    }

    let mut prompt = raw.to_owned();
    let bot_id = state
        .bot_id
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    if is_guild
        && state.settings.require_mention
        && !state.settings.free_response_channels.contains(&channel_id)
    {
        let mention_a = format!("<@{bot_id}>");
        let mention_b = format!("<@!{bot_id}>");
        if bot_id.is_empty() || (!prompt.contains(&mention_a) && !prompt.contains(&mention_b)) {
            return;
        }
        prompt = prompt
            .replace(&mention_a, "")
            .replace(&mention_b, "")
            .trim()
            .to_owned();
    }

    let session_key = format!("dc:{channel_id}");
    if let Some(cmd_reply) =
        handle_discord_command(&state, &user_id, &channel_id, &session_key, &prompt)
    {
        let _ = state
            .client
            .send_chunked_message(&channel_id, &cmd_reply, Some(&msg.id))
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
    run_discord_turn(state, session, session_key, channel_id, msg.id, prompt).await;
}

fn handle_discord_command(
    state: &DiscordState,
    user_id: &str,
    channel_id: &str,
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
        "help" => "**Hermes Agent (Discord Gateway)**\nCommands: `!help`, `!whoami`, `!new`, `!reset`, `!stop`, `!status`, `!sethome`".to_owned(),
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
            "Started a fresh session for this channel.".to_owned()
        }
        "stop" => {
            if let Some(c) = state.active_turns.lock().unwrap_or_else(|p| p.into_inner()).get(session_key) {
                c.store(true, Ordering::SeqCst);
                "Stopping active turn...".to_owned()
            } else {
                "No active turn in this channel.".to_owned()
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
                "Status: **{}**\nHome channel: `{home_ch}`",
                if running { "running" } else { "idle" }
            )
        }
        "sethome" => {
            if !state.settings.is_user_admin(user_id) {
                "Only admins can set the home channel.".to_owned()
            } else if let Some(home) = state.home.as_deref() {
                match save_home_channel(home, channel_id) {
                    Ok(()) => format!("Home channel set to `{channel_id}` for `--deliver discord`."),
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

async fn run_discord_turn(
    state: DiscordState,
    session: Arc<SessionEntry>,
    session_key: String,
    channel_id: String,
    reply_to: String,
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

    let typing_done = Arc::new(Notify::new());
    let typing_task = {
        let client = state.client.clone();
        let ch = channel_id.clone();
        let done = Arc::clone(&typing_done);
        tokio::spawn(async move {
            loop {
                let _ = client.trigger_typing(&ch).await;
                tokio::select! {
                    biased;
                    _ = done.notified() => break,
                    _ = tokio::time::sleep(Duration::from_secs(7)) => {}
                }
            }
        })
    };

    let request = match chat::prepare_platform_request(
        state.home.as_deref(),
        &state.root,
        "discord",
        input,
        session_key.clone(),
        None,
        None,
    ) {
        Ok(r) => r,
        Err(err) => {
            typing_done.notify_one();
            let _ = typing_task.await;
            state
                .active_turns
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&session_key);
            let _ = state
                .client
                .send_chunked_message(&channel_id, &format!("Error: {err}"), Some(&reply_to))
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

    typing_done.notify_one();
    let _ = typing_task.await;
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
        .send_chunked_message(&channel_id, &reply_text, Some(&reply_to))
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use hermes_runtime::discord::tokio_tungstenite;
    use hermes_runtime::discord::tokio_tungstenite::tungstenite::Message as WsMessage;
    use serde_json::{json, Value};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn discord_gateway_ws_identify_mention_sethome_and_cron_delivery() {
        // 1. Mock LLM server.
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
                        json!({"choices": [{"index": 0, "delta": {"role": "assistant", "content": format!("DiscordReply: {last}")}, "finish_reason": null}]}),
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

        // 2. Mock Discord REST API.
        let rest_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let rest_addr = rest_listener.local_addr().unwrap();
        let posted = Arc::new(StdMutex::new(Vec::<(String, Value)>::new()));
        let posted_srv = Arc::clone(&posted);
        let rest_task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = rest_listener.accept().await else {
                    break;
                };
                let p = Arc::clone(&posted_srv);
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
                    if path.ends_with("/messages") {
                        p.lock().unwrap().push((path, val));
                    }
                    let reply = r#"{"id":"m1"}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                        reply.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.flush().await;
                });
            }
        });

        // 3. Mock Discord Gateway WebSocket server.
        let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_addr = ws_listener.local_addr().unwrap();
        let ws_task = tokio::spawn(async move {
            let (stream, _) = ws_listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            // Send HELLO (op 10)
            ws.send(WsMessage::Text(
                json!({"op": 10, "d": {"heartbeat_interval": 30000}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            // Wait for IDENTIFY (op 2)
            let ident = ws.next().await.unwrap().unwrap();
            let ident_val: Value = serde_json::from_str(&ident.to_string()).unwrap();
            assert_eq!(ident_val["op"], 2);
            // Send READY
            ws.send(WsMessage::Text(
                json!({"op": 0, "s": 1, "t": "READY", "d": {"user": {"id": "8888", "username": "hermes_dc"}}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            // Send !sethome from admin and @mention chat message in guild channel 555001
            ws.send(WsMessage::Text(
                json!({
                    "op": 0, "s": 2, "t": "MESSAGE_CREATE",
                    "d": {"id": "msg1", "channel_id": "555001", "guild_id": "g1", "author": {"id": "1001", "username": "alice", "bot": false}, "content": "<@8888> !sethome"}
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
            ws.send(WsMessage::Text(
                json!({
                    "op": 0, "s": 3, "t": "MESSAGE_CREATE",
                    "d": {"id": "msg2", "channel_id": "555001", "guild_id": "g1", "author": {"id": "1001", "username": "alice", "bot": false}, "content": "<@8888> ping discord"}
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
            tokio::time::sleep(Duration::from_secs(30)).await;
        });

        let tmp = std::env::temp_dir().join(format!(
            "hsr-dc-test-{}-{}",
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

        let dc_settings = DiscordSettings {
            enabled: true,
            enabled_explicit: Some(true),
            bot_token: Some("dc-test-token".to_owned()),
            allowed_users: vec!["1001".to_owned()],
            admin_users: vec!["1001".to_owned()],
            allow_all_users: false,
            home_channel: None,
            require_mention: true,
            free_response_channels: Vec::new(),
            api_base_url: format!("http://{rest_addr}/api/v10"),
            gateway_url: Some(format!("ws://{ws_addr}")),
        };

        let shutdown = Arc::new(Notify::new());
        let bot = tokio::spawn(serve_discord(
            Some(tmp.clone()),
            tmp.clone(),
            dc_settings.clone(),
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

        let msgs = posted.lock().unwrap().clone();
        assert!(
            msgs.iter()
                .any(|(_, v)| v["content"].as_str().unwrap_or("").contains("555001")),
            "expected !sethome reply: {msgs:?}"
        );
        assert!(
            msgs.iter().any(|(_, v)| v["content"]
                .as_str()
                .unwrap_or("")
                .contains("DiscordReply: ping discord")),
            "expected agent reply: {msgs:?}"
        );

        // Cron delivery to persisted Discord home channel 555001
        let delivered = hermes_runtime::discord::deliver_cron_message(
            Some(&tmp),
            &dc_settings,
            "discord",
            "Discord cron OK",
        )
        .await
        .unwrap();
        assert!(delivered.contains("555001"), "{delivered}");

        ws_task.abort();
        rest_task.abort();
        llm_task.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
