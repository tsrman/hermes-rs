//! Discord REST + Gateway WebSocket v10 client and cron delivery helper.
//!
//! Shared between the interactive Discord gateway adapter (`hsr gateway run`) and scheduled cron
//! delivery (`--deliver discord[:<channel_id>]`).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::Notify;
#[doc(hidden)]
pub use tokio_tungstenite;
use tokio_tungstenite::tungstenite::Message as WsMessage;

use crate::config::DiscordSettings;
use crate::telegram::chunk_telegram_text;

/// Discord message content hard limit (2000 Unicode chars).
pub const DISCORD_MAX_MESSAGE_CHARS: usize = 2000;
const DISCORD_CHUNK_CHARS: usize = 1950;
/// Gateway intents: GUILDS (1<<0) | GUILD_MESSAGES (1<<9) | DIRECT_MESSAGES (1<<12) | MESSAGE_CONTENT (1<<15).
pub const DISCORD_DEFAULT_INTENTS: u64 = (1 << 0) | (1 << 9) | (1 << 12) | (1 << 15);

#[derive(Clone, Debug, Deserialize)]
pub struct DiscordUser {
    pub id: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub bot: bool,
}

#[derive(Clone, Debug, Deserialize)]
pub struct DiscordMessage {
    pub id: String,
    pub channel_id: String,
    #[serde(default)]
    pub guild_id: Option<String>,
    pub author: DiscordUser,
    #[serde(default)]
    pub content: String,
}

#[derive(Clone, Debug)]
pub enum DiscordGatewayEvent {
    Ready {
        bot_id: String,
        bot_username: String,
    },
    MessageCreate(DiscordMessage),
}

/// Parse `"discord"` (home channel) or `"discord:<channel_id>"`.
pub fn parse_discord_delivery_spec(spec: &str) -> Result<Option<String>, String> {
    let trimmed = spec.trim();
    if trimmed.eq_ignore_ascii_case("discord") {
        return Ok(None);
    }
    let Some(rest) = trimmed
        .strip_prefix("discord:")
        .or_else(|| trimmed.strip_prefix("DISCORD:"))
    else {
        return Err(format!("not a discord delivery target: {trimmed:?}"));
    };
    let id = rest.trim();
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_digit()) {
        return Err(format!("invalid discord channel_id: {id:?}"));
    }
    Ok(Some(id.to_owned()))
}

pub fn home_channel_path(home: &Path) -> PathBuf {
    home.join("cache").join("discord_home.txt")
}

pub fn save_home_channel(home: &Path, channel_id: &str) -> Result<(), String> {
    let path = home_channel_path(home);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("failed creating {}: {e}", parent.display()))?;
    }
    let tmp = path.with_extension("txt.tmp");
    std::fs::write(&tmp, channel_id.trim())
        .map_err(|e| format!("failed writing {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("failed renaming {}: {e}", path.display()))?;
    Ok(())
}

pub fn resolve_home_channel(home: Option<&Path>, settings: &DiscordSettings) -> Option<String> {
    if let Some(home) = home {
        if let Ok(raw) = std::fs::read_to_string(home_channel_path(home)) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    settings
        .home_channel
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

#[derive(Clone)]
pub struct DiscordClient {
    http: reqwest::Client,
    api_base_url: String,
    bot_token: String,
}

impl DiscordClient {
    pub fn new(
        bot_token: impl Into<String>,
        api_base_url: impl Into<String>,
    ) -> Result<Self, String> {
        let token = bot_token.into().trim().to_owned();
        if token.is_empty() {
            return Err("DISCORD_BOT_TOKEN must not be empty".to_owned());
        }
        let base = api_base_url.into().trim().trim_end_matches('/').to_owned();
        validate_url(&base, &["https"], &["http"])?;
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| format!("failed building Discord HTTP client: {e}"))?;
        Ok(Self {
            http,
            api_base_url: base,
            bot_token: token,
        })
    }

    pub fn from_settings(settings: &DiscordSettings) -> Result<Self, String> {
        let token = settings.bot_token.as_deref().ok_or_else(|| {
            "Discord bot token not configured (set DISCORD_BOT_TOKEN or platforms.discord.token)"
                .to_owned()
        })?;
        Self::new(token, settings.api_base_url.clone())
    }

    pub fn bot_token(&self) -> &str {
        &self.bot_token
    }

    fn redact(&self, text: &str) -> String {
        if self.bot_token.is_empty() {
            text.to_owned()
        } else {
            text.replace(&self.bot_token, "<redacted-discord-token>")
        }
    }

    pub async fn get_gateway_url(&self) -> Result<String, String> {
        let url = format!("{}/gateway/bot", self.api_base_url);
        let resp = self
            .http
            .get(&url)
            .header(
                reqwest::header::AUTHORIZATION,
                format!("Bot {}", self.bot_token),
            )
            .send()
            .await
            .map_err(|e| {
                format!(
                    "Discord /gateway/bot failed: {}",
                    self.redact(&e.to_string())
                )
            })?;
        let status = resp.status();
        let body: Value = resp.json().await.map_err(|e| {
            format!(
                "Discord /gateway/bot HTTP {} invalid JSON: {e}",
                status.as_u16()
            )
        })?;
        if !status.is_success() {
            return Err(format!(
                "Discord /gateway/bot returned HTTP {}: {}",
                status.as_u16(),
                self.redact(&body.to_string())
            ));
        }
        let ws = body
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "Discord /gateway/bot returned no url".to_owned())?;
        validate_url(ws, &["wss"], &["ws"])?;
        Ok(format!("{}/?v=10&encoding=json", ws.trim_end_matches('/')))
    }

    pub async fn trigger_typing(&self, channel_id: &str) -> Result<(), String> {
        let url = format!("{}/channels/{channel_id}/typing", self.api_base_url);
        let _ = self
            .http
            .post(&url)
            .header(
                reqwest::header::AUTHORIZATION,
                format!("Bot {}", self.bot_token),
            )
            .send()
            .await
            .map_err(|e| format!("Discord typing failed: {}", self.redact(&e.to_string())))?;
        Ok(())
    }

    pub async fn send_message(
        &self,
        channel_id: &str,
        content: &str,
        reply_to_message_id: Option<&str>,
    ) -> Result<String, String> {
        let url = format!("{}/channels/{channel_id}/messages", self.api_base_url);
        let mut payload = json!({ "content": content });
        if let Some(mid) = reply_to_message_id {
            payload["message_reference"] = json!({
                "message_id": mid,
                "fail_if_not_exists": false,
            });
        }
        let resp = self
            .http
            .post(&url)
            .header(
                reqwest::header::AUTHORIZATION,
                format!("Bot {}", self.bot_token),
            )
            .json(&payload)
            .send()
            .await
            .map_err(|e| {
                format!(
                    "Discord sendMessage failed: {}",
                    self.redact(&e.to_string())
                )
            })?;
        let status = resp.status();
        let body: Value = resp.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            return Err(format!(
                "Discord sendMessage HTTP {}: {}",
                status.as_u16(),
                self.redact(&body.to_string())
            ));
        }
        Ok(body["id"].as_str().unwrap_or("").to_owned())
    }

    pub async fn send_file_message(
        &self,
        channel_id: &str,
        filename: &str,
        bytes: &[u8],
        content: Option<&str>,
        reply_to_message_id: Option<&str>,
    ) -> Result<String, String> {
        let url = format!("{}/channels/{channel_id}/messages", self.api_base_url);
        let mut payload = json!({});
        if let Some(text) = content {
            payload["content"] = json!(text);
        }
        if let Some(mid) = reply_to_message_id {
            payload["message_reference"] = json!({
                "message_id": mid,
                "fail_if_not_exists": false,
            });
        }
        let payload_str = payload.to_string();
        let boundary = "----HermesDiscordFormBoundary9b4e1d2f";
        let body = crate::telegram::build_multipart_body(
            boundary,
            &[("payload_json", &payload_str)],
            "files[0]",
            filename,
            "text/markdown; charset=utf-8",
            bytes,
        );
        let resp = self
            .http
            .post(&url)
            .header(
                reqwest::header::AUTHORIZATION,
                format!("Bot {}", self.bot_token),
            )
            .header(
                reqwest::header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(body)
            .send()
            .await
            .map_err(|e| {
                format!(
                    "Discord sendFileMessage failed: {}",
                    self.redact(&e.to_string())
                )
            })?;
        let status = resp.status();
        let body_val: Value = resp.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            return Err(format!(
                "Discord sendFileMessage HTTP {}: {}",
                status.as_u16(),
                self.redact(&body_val.to_string())
            ));
        }
        Ok(body_val["id"].as_str().unwrap_or("").to_owned())
    }

    pub async fn send_chunked_message(
        &self,
        channel_id: &str,
        text: &str,
        reply_to_message_id: Option<&str>,
    ) -> Result<Vec<String>, String> {
        let (mut chunks, exceeded) = crate::telegram::chunk_telegram_text_bounded(
            text,
            DISCORD_CHUNK_CHARS,
            Some(crate::telegram::MAX_INLINE_CHUNKS),
        );
        if exceeded {
            let caption = format!(
                "Full response attached as response.md ({} chars).",
                text.chars().count()
            );
            if let Ok(id) = self
                .send_file_message(
                    channel_id,
                    "response.md",
                    text.as_bytes(),
                    Some(&caption),
                    reply_to_message_id,
                )
                .await
            {
                return Ok(vec![id]);
            }
            chunks = chunk_telegram_text(text, DISCORD_CHUNK_CHARS);
        }
        let mut ids = Vec::with_capacity(chunks.len());
        for (idx, chunk) in chunks.iter().enumerate() {
            let reply = if idx == 0 { reply_to_message_id } else { None };
            let id = self.send_message(channel_id, chunk, reply).await?;
            ids.push(id);
        }
        Ok(ids)
    }
}

/// Connect to Discord Gateway v10 WebSocket, perform IDENTIFY + heartbeats, and invoke `on_event`
/// for `READY` and `MESSAGE_CREATE` dispatches until `shutdown` is notified.
pub async fn run_discord_gateway_loop<F>(
    ws_url: &str,
    bot_token: &str,
    intents: u64,
    shutdown: Arc<Notify>,
    mut on_event: F,
) -> Result<(), String>
where
    F: FnMut(DiscordGatewayEvent) + Send,
{
    validate_url(ws_url, &["wss"], &["ws"])?;
    let mut backoff = 1u64;
    loop {
        let connect_res = tokio::select! {
            biased;
            _ = shutdown.notified() => return Ok(()),
            res = tokio_tungstenite::connect_async(ws_url) => res,
        };
        let (ws_stream, _) = match connect_res {
            Ok(pair) => {
                backoff = 1;
                pair
            }
            Err(err) => {
                eprintln!("Discord gateway connect error (retrying in {backoff}s): {err}");
                tokio::select! {
                    biased;
                    _ = shutdown.notified() => return Ok(()),
                    _ = tokio::time::sleep(Duration::from_secs(backoff)) => {}
                }
                backoff = (backoff * 2).min(30);
                continue;
            }
        };

        let (mut write, mut read) = ws_stream.split();
        let mut heartbeat_ms: u64 = 41_250;
        let mut last_seq: Option<u64> = None;
        let mut identified = false;
        let mut hb_interval = tokio::time::interval(Duration::from_millis(heartbeat_ms));
        // Skip immediate first tick until HELLO arrives.
        hb_interval.tick().await;

        loop {
            tokio::select! {
                biased;
                _ = shutdown.notified() => {
                    let _ = write.close().await;
                    return Ok(());
                }
                _ = hb_interval.tick(), if identified => {
                    let hb = json!({"op": 1, "d": last_seq});
                    if write.send(WsMessage::Text(hb.to_string().into())).await.is_err() {
                        break;
                    }
                }
                frame = read.next() => {
                    let Some(Ok(msg)) = frame else {
                        break;
                    };
                    let text = match msg {
                        WsMessage::Text(t) => t.to_string(),
                        WsMessage::Close(_) => break,
                        WsMessage::Ping(p) => {
                            let _ = write.send(WsMessage::Pong(p)).await;
                            continue;
                        }
                        _ => continue,
                    };
                    let Ok(payload) = serde_json::from_str::<Value>(&text) else {
                        continue;
                    };
                    if let Some(s) = payload.get("s").and_then(Value::as_u64) {
                        last_seq = Some(s);
                    }
                    let op = payload.get("op").and_then(Value::as_u64).unwrap_or(99);
                    match op {
                        // HELLO -> send IDENTIFY and start heartbeats.
                        10 => {
                            if let Some(ms) = payload.pointer("/d/heartbeat_interval").and_then(Value::as_u64) {
                                heartbeat_ms = ms.max(1000);
                                hb_interval = tokio::time::interval(Duration::from_millis(heartbeat_ms));
                                hb_interval.tick().await;
                            }
                            let identify = json!({
                                "op": 2,
                                "d": {
                                    "token": bot_token,
                                    "intents": intents,
                                    "properties": {
                                        "os": std::env::consts::OS,
                                        "browser": "hermes-rs",
                                        "device": "hermes-rs"
                                    }
                                }
                            });
                            if write.send(WsMessage::Text(identify.to_string().into())).await.is_err() {
                                break;
                            }
                            identified = true;
                        }
                        // HEARTBEAT request from server.
                        1 => {
                            let hb = json!({"op": 1, "d": last_seq});
                            if write.send(WsMessage::Text(hb.to_string().into())).await.is_err() {
                                break;
                            }
                        }
                        // DISPATCH
                        0 => {
                            let kind = payload.get("t").and_then(Value::as_str).unwrap_or("");
                            match kind {
                                "READY" => {
                                    let bot_id = payload
                                        .pointer("/d/user/id")
                                        .and_then(Value::as_str)
                                        .unwrap_or("")
                                        .to_owned();
                                    let bot_username = payload
                                        .pointer("/d/user/username")
                                        .and_then(Value::as_str)
                                        .unwrap_or("hermes")
                                        .to_owned();
                                    on_event(DiscordGatewayEvent::Ready { bot_id, bot_username });
                                }
                                "MESSAGE_CREATE" => {
                                    if let Some(d) = payload.get("d") {
                                        if let Ok(m) = serde_json::from_value::<DiscordMessage>(d.clone()) {
                                            on_event(DiscordGatewayEvent::MessageCreate(m));
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                        // RECONNECT or INVALID_SESSION -> close and reconnect.
                        7 | 9 => break,
                        _ => {}
                    }
                }
            }
        }

        tokio::select! {
            biased;
            _ = shutdown.notified() => return Ok(()),
            _ = tokio::time::sleep(Duration::from_secs(backoff)) => {}
        }
        backoff = (backoff * 2).min(30);
    }
}

pub async fn deliver_cron_message(
    home: Option<&Path>,
    settings: &DiscordSettings,
    spec: &str,
    text: &str,
) -> Result<String, String> {
    let explicit = parse_discord_delivery_spec(spec)?;
    let channel_id = match explicit {
        Some(ch) => ch,
        None => resolve_home_channel(home, settings).ok_or_else(|| {
            "Discord home channel is not configured (set DISCORD_HOME_CHANNEL or run !sethome in Discord)"
                .to_owned()
        })?,
    };
    let client = DiscordClient::from_settings(settings)?;
    let ids = client.send_chunked_message(&channel_id, text, None).await?;
    Ok(format!(
        "delivered to discord:{channel_id} ({} msg)",
        ids.len()
    ))
}

fn validate_url(
    raw: &str,
    secure_schemes: &[&str],
    loopback_schemes: &[&str],
) -> Result<(), String> {
    let parsed =
        reqwest::Url::parse(raw).map_err(|e| format!("invalid Discord URL {raw:?}: {e}"))?;
    let scheme = parsed.scheme();
    if secure_schemes.contains(&scheme) {
        return Ok(());
    }
    if loopback_schemes.contains(&scheme) {
        let host = parsed.host_str().unwrap_or("");
        if matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]") {
            return Ok(());
        }
        return Err(format!(
            "Discord URL must use TLS ({secure_schemes:?}); insecure scheme only allowed on loopback (got {raw:?})"
        ));
    }
    Err(format!("unsupported scheme {scheme:?} in Discord URL"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_discord_delivery_specs_and_checks_tls() {
        assert_eq!(parse_discord_delivery_spec("discord").unwrap(), None);
        assert_eq!(
            parse_discord_delivery_spec("discord:1234567890").unwrap(),
            Some("1234567890".to_owned())
        );
        assert!(parse_discord_delivery_spec("discord:abc").is_err());
        assert!(parse_discord_delivery_spec("slack:123").is_err());
        assert!(validate_url("https://discord.com/api/v10", &["https"], &["http"]).is_ok());
        assert!(validate_url("http://127.0.0.1:9000", &["https"], &["http"]).is_ok());
        assert!(validate_url("http://evil.example.com", &["https"], &["http"]).is_err());
        assert!(validate_url("ws://127.0.0.1:9000", &["wss"], &["ws"]).is_ok());
        assert!(validate_url("ws://evil.example.com", &["wss"], &["ws"]).is_err());
    }

    #[tokio::test]
    async fn long_discord_replies_over_eight_chunks_upload_markdown_file() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let mut req = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let n = stream.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                req.extend_from_slice(&buf[..n]);
                if req.windows(4).any(|w| w == b"--\r\n") {
                    break;
                }
            }
            let body = r#"{"id":"999001"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            String::from_utf8_lossy(&req).into_owned()
        });

        let client = DiscordClient::new("bot-tok", format!("http://{addr}")).unwrap();
        let long_md = (0..10)
            .map(|i| format!("Part {i}: {}\n\n", "y".repeat(1850)))
            .collect::<String>();
        let ids = client
            .send_chunked_message("12345", &long_md, None)
            .await
            .expect("send_file_message");
        assert_eq!(ids, vec!["999001".to_owned()]);
        let captured = server.await.expect("server");
        assert!(captured.starts_with("POST /channels/12345/messages "));
        assert!(captured.contains("multipart/form-data"));
        assert!(captured.contains("filename=\"response.md\""));
        assert!(captured.contains("Part 9:"));
    }
}
