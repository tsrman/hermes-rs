//! Slack Web API + Socket Mode WebSocket client and cron delivery helper.
//!
//! Shared between the interactive Slack gateway adapter (`hsr gateway run`) and scheduled cron
//! delivery (`--deliver slack[:<channel_id>]`).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::sync::Notify;
use tokio_tungstenite::tungstenite::Message as WsMessage;

use crate::config::SlackSettings;
use crate::telegram::chunk_telegram_text;

const SLACK_CHUNK_CHARS: usize = 3900;

#[derive(Clone, Debug)]
pub struct SlackIncomingMessage {
    pub channel: String,
    pub channel_type: String,
    pub user: String,
    pub text: String,
    pub ts: String,
    pub thread_ts: Option<String>,
    pub is_app_mention: bool,
}

/// Parse `"slack"` (home channel) or `"slack:<channel_id>"`.
pub fn parse_slack_delivery_spec(spec: &str) -> Result<Option<String>, String> {
    let trimmed = spec.trim();
    if trimmed.eq_ignore_ascii_case("slack") {
        return Ok(None);
    }
    let Some(rest) = trimmed
        .strip_prefix("slack:")
        .or_else(|| trimmed.strip_prefix("SLACK:"))
    else {
        return Err(format!("not a slack delivery target: {trimmed:?}"));
    };
    let id = rest.trim();
    if id.is_empty()
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(format!("invalid slack channel_id: {id:?}"));
    }
    Ok(Some(id.to_owned()))
}

pub fn home_channel_path(home: &Path) -> PathBuf {
    home.join("cache").join("slack_home.txt")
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

pub fn resolve_home_channel(home: Option<&Path>, settings: &SlackSettings) -> Option<String> {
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
pub struct SlackClient {
    http: reqwest::Client,
    api_base_url: String,
    bot_token: String,
}

impl SlackClient {
    pub fn new(
        bot_token: impl Into<String>,
        api_base_url: impl Into<String>,
    ) -> Result<Self, String> {
        let token = bot_token.into().trim().to_owned();
        if token.is_empty() {
            return Err("SLACK_BOT_TOKEN must not be empty".to_owned());
        }
        let base = api_base_url.into().trim().trim_end_matches('/').to_owned();
        validate_url(&base, &["https"], &["http"])?;
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| format!("failed building Slack HTTP client: {e}"))?;
        Ok(Self {
            http,
            api_base_url: base,
            bot_token: token,
        })
    }

    pub fn from_settings(settings: &SlackSettings) -> Result<Self, String> {
        let token = settings.bot_token.as_deref().ok_or_else(|| {
            "Slack bot token not configured (set SLACK_BOT_TOKEN or platforms.slack.bot_token)"
                .to_owned()
        })?;
        Self::new(token, settings.api_base_url.clone())
    }

    fn redact(&self, text: &str) -> String {
        if self.bot_token.is_empty() {
            text.to_owned()
        } else {
            text.replace(&self.bot_token, "<redacted-slack-token>")
        }
    }

    async fn api_post(&self, method: &str, token: &str, body: &Value) -> Result<Value, String> {
        let url = format!("{}/{}", self.api_base_url, method);
        let resp = self
            .http
            .post(&url)
            .bearer_auth(token)
            .json(body)
            .send()
            .await
            .map_err(|e| {
                format!(
                    "Slack {method} request failed: {}",
                    self.redact(&e.to_string())
                        .replace(token, "<redacted-slack-token>")
                )
            })?;
        let status = resp.status();
        let val: Value = resp
            .json()
            .await
            .map_err(|e| format!("Slack {method} HTTP {} invalid JSON: {e}", status.as_u16()))?;
        if !status.is_success() || val.get("ok").and_then(Value::as_bool) != Some(true) {
            let err = val
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("unknown_error");
            return Err(format!(
                "Slack {method} error (HTTP {}): {err}",
                status.as_u16()
            ));
        }
        Ok(val)
    }

    pub async fn auth_test(&self) -> Result<(String, String), String> {
        let res = self
            .api_post("auth.test", &self.bot_token, &json!({}))
            .await?;
        let user_id = res["user_id"].as_str().unwrap_or("").to_owned();
        let user = res["user"].as_str().unwrap_or("hermes").to_owned();
        Ok((user_id, user))
    }

    pub async fn open_socket_mode_url(&self, app_token: &str) -> Result<String, String> {
        let res = self
            .api_post("apps.connections.open", app_token, &json!({}))
            .await?;
        let url = res["url"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "Slack apps.connections.open returned no url".to_owned())?;
        validate_url(url, &["wss"], &["ws"])?;
        Ok(url.to_owned())
    }

    pub async fn post_message(
        &self,
        channel: &str,
        text: &str,
        thread_ts: Option<&str>,
    ) -> Result<String, String> {
        let mut payload = json!({
            "channel": channel,
            "text": text,
        });
        if let Some(ts) = thread_ts.filter(|s| !s.is_empty()) {
            payload["thread_ts"] = json!(ts);
        }
        let res = self
            .api_post("chat.postMessage", &self.bot_token, &payload)
            .await?;
        Ok(res["ts"].as_str().unwrap_or("").to_owned())
    }

    pub async fn post_chunked_message(
        &self,
        channel: &str,
        text: &str,
        thread_ts: Option<&str>,
    ) -> Result<Vec<String>, String> {
        let chunks = chunk_telegram_text(text, SLACK_CHUNK_CHARS);
        let mut ts_list = Vec::with_capacity(chunks.len());
        for chunk in chunks {
            let ts = self.post_message(channel, &chunk, thread_ts).await?;
            ts_list.push(ts);
        }
        Ok(ts_list)
    }
}

/// Connect to Slack Socket Mode (`apps.connections.open`), immediately ACK every envelope, and
/// invoke `on_message` for incoming `message` and `app_mention` events until `shutdown` is notified.
pub async fn run_slack_socket_mode_loop<F>(
    client: &SlackClient,
    app_token: &str,
    shutdown: Arc<Notify>,
    mut on_message: F,
) -> Result<(), String>
where
    F: FnMut(SlackIncomingMessage) + Send,
{
    let mut backoff = 1u64;
    loop {
        let ws_url = tokio::select! {
            biased;
            _ = shutdown.notified() => return Ok(()),
            res = client.open_socket_mode_url(app_token) => match res {
                Ok(u) => u,
                Err(err) => {
                    eprintln!("Slack apps.connections.open failed (retrying in {backoff}s): {err}");
                    tokio::select! {
                        biased;
                        _ = shutdown.notified() => return Ok(()),
                        _ = tokio::time::sleep(Duration::from_secs(backoff)) => {}
                    }
                    backoff = (backoff * 2).min(30);
                    continue;
                }
            }
        };

        let connect_res = tokio::select! {
            biased;
            _ = shutdown.notified() => return Ok(()),
            res = tokio_tungstenite::connect_async(&ws_url) => res,
        };
        let (ws_stream, _) = match connect_res {
            Ok(pair) => {
                backoff = 1;
                pair
            }
            Err(err) => {
                eprintln!("Slack Socket Mode connect failed (retrying in {backoff}s): {err}");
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
        loop {
            tokio::select! {
                biased;
                _ = shutdown.notified() => {
                    let _ = write.close().await;
                    return Ok(());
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
                    let Ok(env) = serde_json::from_str::<Value>(&text) else {
                        continue;
                    };
                    // Acknowledge envelope immediately per Slack Socket Mode contract.
                    if let Some(eid) = env.get("envelope_id").and_then(Value::as_str) {
                        let ack = json!({"envelope_id": eid});
                        if write.send(WsMessage::Text(ack.to_string().into())).await.is_err() {
                            break;
                        }
                    }
                    let env_type = env.get("type").and_then(Value::as_str).unwrap_or("");
                    if env_type == "disconnect" {
                        break;
                    }
                    if env_type != "events_api" {
                        continue;
                    }
                    let Some(ev) = env.pointer("/payload/event") else {
                        continue;
                    };
                    let ev_type = ev.get("type").and_then(Value::as_str).unwrap_or("");
                    if !matches!(ev_type, "message" | "app_mention") {
                        continue;
                    }
                    // Ignore bot messages and message edits/deletes.
                    if ev.get("bot_id").is_some() || ev.get("subtype").is_some() {
                        continue;
                    }
                    let Some(channel) = ev.get("channel").and_then(Value::as_str) else {
                        continue;
                    };
                    let Some(user) = ev.get("user").and_then(Value::as_str) else {
                        continue;
                    };
                    let msg_text = ev.get("text").and_then(Value::as_str).unwrap_or("").to_owned();
                    let ts = ev.get("ts").and_then(Value::as_str).unwrap_or("").to_owned();
                    let thread_ts = ev
                        .get("thread_ts")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    let channel_type = ev
                        .get("channel_type")
                        .and_then(Value::as_str)
                        .unwrap_or(if channel.starts_with('D') { "im" } else { "channel" })
                        .to_owned();
                    on_message(SlackIncomingMessage {
                        channel: channel.to_owned(),
                        channel_type,
                        user: user.to_owned(),
                        text: msg_text,
                        ts,
                        thread_ts,
                        is_app_mention: ev_type == "app_mention",
                    });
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
    settings: &SlackSettings,
    spec: &str,
    text: &str,
) -> Result<String, String> {
    let explicit = parse_slack_delivery_spec(spec)?;
    let channel = match explicit {
        Some(ch) => ch,
        None => resolve_home_channel(home, settings).ok_or_else(|| {
            "Slack home channel is not configured (set SLACK_HOME_CHANNEL or run !sethome in Slack)"
                .to_owned()
        })?,
    };
    let client = SlackClient::from_settings(settings)?;
    let ids = client.post_chunked_message(&channel, text, None).await?;
    Ok(format!("delivered to slack:{channel} ({} msg)", ids.len()))
}

fn validate_url(
    raw: &str,
    secure_schemes: &[&str],
    loopback_schemes: &[&str],
) -> Result<(), String> {
    let parsed = reqwest::Url::parse(raw).map_err(|e| format!("invalid Slack URL {raw:?}: {e}"))?;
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
            "Slack URL must use TLS ({secure_schemes:?}); insecure scheme only allowed on loopback (got {raw:?})"
        ));
    }
    Err(format!("unsupported scheme {scheme:?} in Slack URL"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_slack_delivery_specs_and_checks_tls() {
        assert_eq!(parse_slack_delivery_spec("slack").unwrap(), None);
        assert_eq!(
            parse_slack_delivery_spec("slack:C01234567").unwrap(),
            Some("C01234567".to_owned())
        );
        assert!(parse_slack_delivery_spec("slack:bad/id").is_err());
        assert!(parse_slack_delivery_spec("discord:123").is_err());
        assert!(validate_url("https://slack.com/api", &["https"], &["http"]).is_ok());
        assert!(validate_url("http://127.0.0.1:9000", &["https"], &["http"]).is_ok());
        assert!(validate_url("http://evil.example.com", &["https"], &["http"]).is_err());
    }
}
