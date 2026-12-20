//! Telegram Bot API HTTP client, message chunking/formatting, and home-channel persistence.
//!
//! Shared between the interactive Telegram gateway adapter (`hsr gateway run`) and scheduled cron
//! delivery (`--deliver telegram[:<chat_id>[:<thread_id>]]`).

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::config::TelegramSettings;

/// Telegram Bot API hard limit on `text` length per message (UTF-16 / Unicode chars).
pub const TELEGRAM_MAX_MESSAGE_CHARS: usize = 4096;
/// Safe default chunk size leaving room for HTML tags when formatting Markdown.
const DEFAULT_CHUNK_CHARS: usize = 3900;
/// Replies longer than this many chunks are uploaded as a `response.md` document attachment.
pub const MAX_INLINE_CHUNKS: usize = 8;
/// Maximum file download size for inbound photos/documents (20 MiB — Telegram Bot API standard limit).
pub const TELEGRAM_MAX_DOWNLOAD_BYTES: usize = 20 * 1024 * 1024;

/// Build a zero-dependency `multipart/form-data` request body for Bot API file uploads.
pub(crate) fn build_multipart_body(
    boundary: &str,
    fields: &[(&str, &str)],
    file_field: &str,
    filename: &str,
    content_type: &str,
    file_bytes: &[u8],
) -> Vec<u8> {
    let mut body = Vec::with_capacity(file_bytes.len() + 512);
    for (name, value) in fields {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n").as_bytes(),
        );
        body.extend_from_slice(value.as_bytes());
        body.extend_from_slice(b"\r\n");
    }
    let safe_filename: String = filename
        .chars()
        .filter(|c| !matches!(c, '"' | '\r' | '\n' | '\\'))
        .collect();
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        format!(
            "Content-Disposition: form-data; name=\"{file_field}\"; filename=\"{safe_filename}\"\r\nContent-Type: {content_type}\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(file_bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelegramTarget {
    pub chat_id: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<i64>,
}

impl TelegramTarget {
    pub fn display(&self) -> String {
        match self.thread_id {
            Some(tid) => format!("{}:{}", self.chat_id, tid),
            None => self.chat_id.to_string(),
        }
    }
}

/// Parse `"telegram"`, `"telegram:<chat_id>"`, or `"telegram:<chat_id>:<thread_id>"`.
/// Returns `Ok(None)` when the spec is plain `"telegram"` (meaning use the configured home channel),
/// `Ok(Some(target))` for an explicit target, or `Err(reason)` if malformed.
pub fn parse_telegram_delivery_spec(spec: &str) -> Result<Option<TelegramTarget>, String> {
    let trimmed = spec.trim();
    if trimmed.eq_ignore_ascii_case("telegram") {
        return Ok(None);
    }
    let Some(rest) = trimmed
        .strip_prefix("telegram:")
        .or_else(|| trimmed.strip_prefix("TELEGRAM:"))
    else {
        return Err(format!("not a telegram delivery target: {trimmed:?}"));
    };
    parse_target_coords(rest).map(Some)
}

/// Parse `"<chat_id>"` or `"<chat_id>:<thread_id>"`.
pub fn parse_target_coords(raw: &str) -> Result<TelegramTarget, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("telegram chat_id must not be empty".to_owned());
    }
    let mut parts = trimmed.split(':');
    let chat_str = parts.next().unwrap_or("");
    let chat_id = chat_str
        .trim()
        .parse::<i64>()
        .map_err(|_| format!("invalid telegram chat_id: {chat_str:?}"))?;
    let thread_id = match parts.next() {
        None => None,
        Some(ts) => {
            if parts.next().is_some() {
                return Err(format!(
                    "invalid telegram target {trimmed:?}: expected <chat_id> or <chat_id>:<thread_id>"
                ));
            }
            let tid = ts
                .trim()
                .parse::<i64>()
                .map_err(|_| format!("invalid telegram thread_id: {ts:?}"))?;
            if tid <= 0 {
                return Err(format!("telegram thread_id must be positive (got {tid})"));
            }
            Some(tid)
        }
    };
    Ok(TelegramTarget { chat_id, thread_id })
}

pub fn home_channel_path(home: &Path) -> PathBuf {
    home.join("cache").join("telegram_home.json")
}

pub fn save_home_channel(home: &Path, target: &TelegramTarget) -> Result<(), String> {
    let path = home_channel_path(home);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("failed creating {}: {e}", parent.display()))?;
    }
    let tmp = path.with_extension("json.tmp");
    let body = serde_json::to_vec_pretty(target).map_err(|e| e.to_string())?;
    std::fs::write(&tmp, body).map_err(|e| format!("failed writing {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("failed renaming {}: {e}", path.display()))?;
    Ok(())
}

/// Resolve the home channel target: persisted `/sethome` cache takes precedence over config/env.
pub fn resolve_home_channel(
    home: Option<&Path>,
    settings: &TelegramSettings,
) -> Result<Option<TelegramTarget>, String> {
    if let Some(home) = home {
        let path = home_channel_path(home);
        if let Ok(bytes) = std::fs::read(&path) {
            if let Ok(target) = serde_json::from_slice::<TelegramTarget>(&bytes) {
                return Ok(Some(target));
            }
        }
    }
    match settings.home_channel.as_deref() {
        Some(raw) => parse_target_coords(raw).map(Some),
        None => Ok(None),
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct TgBotInfo {
    pub id: i64,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub first_name: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct TgUser {
    pub id: i64,
    #[serde(default)]
    pub is_bot: bool,
    #[serde(default)]
    pub first_name: String,
    #[serde(default)]
    pub username: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct TgChat {
    pub id: i64,
    #[serde(rename = "type", default)]
    pub chat_type: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub username: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct TgPhotoSize {
    pub file_id: String,
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
    #[serde(default)]
    pub file_size: Option<u64>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct TgDocument {
    pub file_id: String,
    #[serde(default)]
    pub file_name: Option<String>,
    #[serde(default)]
    pub mime_type: Option<String>,
    #[serde(default)]
    pub file_size: Option<u64>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct TgVoice {
    pub file_id: String,
    #[serde(default)]
    pub duration: u32,
    #[serde(default)]
    pub mime_type: Option<String>,
    #[serde(default)]
    pub file_size: Option<u64>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct TgAudio {
    pub file_id: String,
    #[serde(default)]
    pub duration: u32,
    #[serde(default)]
    pub file_name: Option<String>,
    #[serde(default)]
    pub mime_type: Option<String>,
    #[serde(default)]
    pub file_size: Option<u64>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct TgMessage {
    pub message_id: i64,
    #[serde(default)]
    pub message_thread_id: Option<i64>,
    #[serde(default)]
    pub from: Option<TgUser>,
    pub chat: TgChat,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub caption: Option<String>,
    #[serde(default)]
    pub photo: Vec<TgPhotoSize>,
    #[serde(default)]
    pub document: Option<TgDocument>,
    #[serde(default)]
    pub voice: Option<TgVoice>,
    #[serde(default)]
    pub audio: Option<TgAudio>,
    #[serde(default)]
    pub media_group_id: Option<String>,
    #[serde(default)]
    pub reply_to_message: Option<Box<TgMessage>>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct TgCallbackQuery {
    pub id: String,
    pub from: TgUser,
    #[serde(default)]
    pub message: Option<TgMessage>,
    #[serde(default)]
    pub data: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct TgUpdate {
    pub update_id: i64,
    #[serde(default)]
    pub message: Option<TgMessage>,
    #[serde(default)]
    pub callback_query: Option<TgCallbackQuery>,
}

#[derive(Clone, Debug, Serialize)]
pub struct TgInlineKeyboardButton {
    pub text: String,
    pub callback_data: String,
}

#[derive(Clone, Debug, Deserialize)]
struct TgApiEnvelope<T> {
    ok: bool,
    result: Option<T>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    error_code: Option<u16>,
}

#[derive(Clone, Debug, Deserialize)]
struct TgFileInfo {
    #[serde(default)]
    file_path: Option<String>,
    #[serde(default)]
    file_size: Option<u64>,
}

#[derive(Clone)]
pub struct TelegramClient {
    http: reqwest::Client,
    api_base_url: String,
    bot_token: String,
}

impl TelegramClient {
    pub fn new(
        bot_token: impl Into<String>,
        api_base_url: impl Into<String>,
    ) -> Result<Self, String> {
        let token = bot_token.into().trim().to_owned();
        if token.is_empty() {
            return Err("TELEGRAM_BOT_TOKEN must not be empty".to_owned());
        }
        let base = api_base_url.into().trim().trim_end_matches('/').to_owned();
        validate_api_base_url(&base)?;
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(90))
            .build()
            .map_err(|e| format!("failed building Telegram HTTP client: {e}"))?;
        Ok(Self {
            http,
            api_base_url: base,
            bot_token: token,
        })
    }

    pub fn from_settings(settings: &TelegramSettings) -> Result<Self, String> {
        let token = settings.bot_token.as_deref().ok_or_else(|| {
            "Telegram bot token not configured (set TELEGRAM_BOT_TOKEN or platforms.telegram.token)"
                .to_owned()
        })?;
        Self::new(token, settings.api_base_url.clone())
    }

    fn redact(&self, text: &str) -> String {
        if self.bot_token.is_empty() {
            text.to_owned()
        } else {
            text.replace(&self.bot_token, "<redacted-bot-token>")
        }
    }

    fn method_url(&self, method: &str) -> String {
        format!("{}/bot{}/{}", self.api_base_url, self.bot_token, method)
    }

    async fn call<T: for<'de> Deserialize<'de>>(
        &self,
        method: &str,
        payload: &Value,
        timeout: Option<Duration>,
    ) -> Result<T, String> {
        let url = self.method_url(method);
        let mut req = self.http.post(&url).json(payload);
        if let Some(t) = timeout {
            req = req.timeout(t);
        }
        let resp = req.send().await.map_err(|e| {
            format!(
                "Telegram {method} request failed: {}",
                self.redact(&e.to_string())
            )
        })?;
        let status = resp.status();
        let bytes = resp.bytes().await.map_err(|e| {
            format!(
                "Telegram {method} read failed: {}",
                self.redact(&e.to_string())
            )
        })?;
        let env: TgApiEnvelope<T> = serde_json::from_slice(&bytes).map_err(|e| {
            format!(
                "Telegram {method} HTTP {} invalid JSON: {e}",
                status.as_u16()
            )
        })?;
        if !env.ok {
            let code = env.error_code.unwrap_or(status.as_u16());
            let desc = env
                .description
                .unwrap_or_else(|| "unknown error".to_owned());
            return Err(format!(
                "Telegram {method} error ({code}): {}",
                self.redact(&desc)
            ));
        }
        env.result
            .ok_or_else(|| format!("Telegram {method} returned ok=true without result"))
    }

    pub async fn get_me(&self) -> Result<TgBotInfo, String> {
        self.call("getMe", &json!({}), Some(Duration::from_secs(15)))
            .await
    }

    pub async fn get_updates(
        &self,
        offset: Option<i64>,
        timeout_secs: u64,
    ) -> Result<Vec<TgUpdate>, String> {
        let mut payload = json!({
            "timeout": timeout_secs,
            "allowed_updates": ["message", "callback_query"],
        });
        if let Some(off) = offset {
            payload["offset"] = json!(off);
        }
        self.call(
            "getUpdates",
            &payload,
            Some(Duration::from_secs(timeout_secs.saturating_add(15))),
        )
        .await
    }

    pub async fn send_chat_action(
        &self,
        chat_id: i64,
        thread_id: Option<i64>,
        action: &str,
    ) -> Result<(), String> {
        let mut payload = json!({
            "chat_id": chat_id,
            "action": action,
        });
        if let Some(tid) = thread_id {
            payload["message_thread_id"] = json!(tid);
        }
        let _: bool = self
            .call("sendChatAction", &payload, Some(Duration::from_secs(10)))
            .await?;
        Ok(())
    }

    pub async fn send_message(
        &self,
        chat_id: i64,
        thread_id: Option<i64>,
        text: &str,
        parse_mode: Option<&str>,
        reply_to_message_id: Option<i64>,
        inline_keyboard: Option<&[Vec<TgInlineKeyboardButton>]>,
    ) -> Result<TgMessage, String> {
        let mut payload = json!({
            "chat_id": chat_id,
            "text": text,
        });
        if let Some(tid) = thread_id {
            payload["message_thread_id"] = json!(tid);
        }
        if let Some(mode) = parse_mode {
            payload["parse_mode"] = json!(mode);
        }
        if let Some(reply_id) = reply_to_message_id {
            payload["reply_parameters"] = json!({
                "message_id": reply_id,
                "allow_sending_without_reply": true,
            });
        }
        if let Some(rows) = inline_keyboard {
            payload["reply_markup"] = json!({ "inline_keyboard": rows });
        }
        self.call("sendMessage", &payload, Some(Duration::from_secs(20)))
            .await
    }

    /// Upload a file via Telegram Bot API `sendDocument` using `multipart/form-data`.
    #[allow(clippy::too_many_arguments)]
    pub async fn send_document(
        &self,
        chat_id: i64,
        thread_id: Option<i64>,
        filename: &str,
        bytes: &[u8],
        caption: Option<&str>,
        reply_to_message_id: Option<i64>,
        inline_keyboard: Option<&[Vec<TgInlineKeyboardButton>]>,
    ) -> Result<TgMessage, String> {
        let boundary = "----HermesTelegramFormBoundary7f9c3e2a";
        let chat_str = chat_id.to_string();
        let thread_str = thread_id.map(|t| t.to_string());
        let reply_str = reply_to_message_id.map(|id| {
            json!({
                "message_id": id,
                "allow_sending_without_reply": true,
            })
            .to_string()
        });
        let markup_str = inline_keyboard.map(|rows| json!({ "inline_keyboard": rows }).to_string());

        let mut fields: Vec<(&str, &str)> = vec![("chat_id", &chat_str)];
        if let Some(tid) = thread_str.as_deref() {
            fields.push(("message_thread_id", tid));
        }
        if let Some(cap) = caption {
            fields.push(("caption", cap));
        }
        if let Some(rp) = reply_str.as_deref() {
            fields.push(("reply_parameters", rp));
        }
        if let Some(mk) = markup_str.as_deref() {
            fields.push(("reply_markup", mk));
        }
        let body = build_multipart_body(
            boundary,
            &fields,
            "document",
            filename,
            "text/markdown; charset=utf-8",
            bytes,
        );
        let url = format!("{}/bot{}/sendDocument", self.api_base_url, self.bot_token);
        let resp = self
            .http
            .post(&url)
            .timeout(Duration::from_secs(30))
            .header(
                reqwest::header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(body)
            .send()
            .await
            .map_err(|e| {
                format!(
                    "Telegram sendDocument request failed: {}",
                    self.redact(&e.to_string())
                )
            })?;
        let status = resp.status();
        let env: TgApiEnvelope<TgMessage> = resp.json().await.map_err(|e| {
            format!(
                "Telegram sendDocument invalid JSON (HTTP {}): {}",
                status.as_u16(),
                self.redact(&e.to_string())
            )
        })?;
        if !env.ok {
            let code = env.error_code.unwrap_or(status.as_u16());
            let desc = env
                .description
                .as_deref()
                .map(|d| self.redact(d))
                .unwrap_or_else(|| "unknown error".to_owned());
            return Err(format!("Telegram sendDocument failed ({code}): {desc}"));
        }
        env.result
            .ok_or_else(|| "Telegram sendDocument returned ok=true without result".to_owned())
    }

    /// Sends Markdown text formatted as safe Telegram HTML, falling back to plain text on entity
    /// parse errors, and automatically chunking messages longer than 4096 characters.
    /// Replies exceeding [`MAX_INLINE_CHUNKS`] chunks are uploaded as a `response.md` attachment
    /// (falling back to chunked messages if `sendDocument` fails).
    pub async fn send_formatted_chunks(
        &self,
        chat_id: i64,
        thread_id: Option<i64>,
        markdown: &str,
        reply_to_message_id: Option<i64>,
        inline_keyboard: Option<&[Vec<TgInlineKeyboardButton>]>,
    ) -> Result<Vec<i64>, String> {
        let (mut chunks, exceeded) =
            chunk_telegram_text_bounded(markdown, DEFAULT_CHUNK_CHARS, Some(MAX_INLINE_CHUNKS));
        if exceeded {
            let caption = format!(
                "Full response attached as response.md ({} chars).",
                markdown.chars().count()
            );
            if let Ok(msg) = self
                .send_document(
                    chat_id,
                    thread_id,
                    "response.md",
                    markdown.as_bytes(),
                    Some(&caption),
                    reply_to_message_id,
                    inline_keyboard,
                )
                .await
            {
                return Ok(vec![msg.message_id]);
            }
            chunks = chunk_telegram_text(markdown, DEFAULT_CHUNK_CHARS);
        }
        let mut sent_ids = Vec::with_capacity(chunks.len());
        let last_idx = chunks.len().saturating_sub(1);
        for (idx, chunk) in chunks.iter().enumerate() {
            let reply_id = if idx == 0 { reply_to_message_id } else { None };
            let kb = if idx == last_idx {
                inline_keyboard
            } else {
                None
            };
            let html = markdown_to_telegram_html(chunk);
            let msg = if html.chars().count() <= TELEGRAM_MAX_MESSAGE_CHARS {
                match self
                    .send_message(chat_id, thread_id, &html, Some("HTML"), reply_id, kb)
                    .await
                {
                    Ok(m) => m,
                    Err(err) if err.contains("(400)") => {
                        let plain = truncate_chars(chunk, TELEGRAM_MAX_MESSAGE_CHARS);
                        self.send_message(chat_id, thread_id, &plain, None, reply_id, kb)
                            .await?
                    }
                    Err(err) => return Err(err),
                }
            } else {
                let plain = truncate_chars(chunk, TELEGRAM_MAX_MESSAGE_CHARS);
                self.send_message(chat_id, thread_id, &plain, None, reply_id, kb)
                    .await?
            };
            sent_ids.push(msg.message_id);
        }
        Ok(sent_ids)
    }

    pub async fn edit_message_text(
        &self,
        chat_id: i64,
        message_id: i64,
        text: &str,
        parse_mode: Option<&str>,
        inline_keyboard: Option<&[Vec<TgInlineKeyboardButton>]>,
    ) -> Result<(), String> {
        let mut payload = json!({
            "chat_id": chat_id,
            "message_id": message_id,
            "text": text,
        });
        if let Some(mode) = parse_mode {
            payload["parse_mode"] = json!(mode);
        }
        if let Some(rows) = inline_keyboard {
            payload["reply_markup"] = json!({ "inline_keyboard": rows });
        }
        let _: Value = match self
            .call("editMessageText", &payload, Some(Duration::from_secs(15)))
            .await
        {
            Ok(v) => v,
            // Telegram returns 400 "message is not modified" when text is identical; treat as OK.
            Err(err) if err.contains("message is not modified") => Value::Null,
            Err(err) => return Err(err),
        };
        Ok(())
    }

    pub async fn answer_callback_query(
        &self,
        callback_query_id: &str,
        text: Option<&str>,
    ) -> Result<(), String> {
        let mut payload = json!({
            "callback_query_id": callback_query_id,
        });
        if let Some(msg) = text {
            payload["text"] = json!(truncate_chars(msg, 200));
        }
        let _: bool = self
            .call(
                "answerCallbackQuery",
                &payload,
                Some(Duration::from_secs(10)),
            )
            .await?;
        Ok(())
    }

    pub async fn download_file(
        &self,
        file_id: &str,
        max_bytes: usize,
    ) -> Result<(String, Vec<u8>), String> {
        let info: TgFileInfo = self
            .call(
                "getFile",
                &json!({ "file_id": file_id }),
                Some(Duration::from_secs(15)),
            )
            .await?;
        if let Some(sz) = info.file_size {
            if sz as usize > max_bytes {
                return Err(format!(
                    "Telegram file exceeds size limit ({sz} > {max_bytes} bytes)"
                ));
            }
        }
        let file_path = info
            .file_path
            .filter(|p| !p.trim().is_empty())
            .ok_or_else(|| "Telegram getFile returned no file_path".to_owned())?;
        let url = format!(
            "{}/file/bot{}/{}",
            self.api_base_url,
            self.bot_token,
            file_path.trim_start_matches('/')
        );
        let resp = self
            .http
            .get(&url)
            .timeout(Duration::from_secs(60))
            .send()
            .await
            .map_err(|e| {
                format!(
                    "Telegram file download failed: {}",
                    self.redact(&e.to_string())
                )
            })?;
        if !resp.status().is_success() {
            return Err(format!(
                "Telegram file download returned HTTP {}",
                resp.status().as_u16()
            ));
        }
        if let Some(len) = resp.content_length() {
            if len > max_bytes as u64 {
                return Err(format!(
                    "Telegram file exceeds size limit ({len} > {max_bytes} bytes)"
                ));
            }
        }
        let mut bytes = Vec::with_capacity(
            resp.content_length()
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(0)
                .min(max_bytes)
                .min(64 * 1024),
        );
        let mut resp = resp;
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| format!("Telegram file read failed: {}", self.redact(&e.to_string())))?
        {
            let remaining = max_bytes.saturating_sub(bytes.len());
            if chunk.len() > remaining {
                return Err(format!(
                    "Telegram downloaded file exceeds size limit (>{max_bytes} bytes)"
                ));
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok((file_path, bytes))
    }
}

fn validate_api_base_url(raw: &str) -> Result<(), String> {
    let parsed = reqwest::Url::parse(raw)
        .map_err(|e| format!("invalid TELEGRAM_API_BASE_URL {raw:?}: {e}"))?;
    match parsed.scheme() {
        "https" => Ok(()),
        "http" => {
            let host = parsed.host_str().unwrap_or("");
            let is_loopback = matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]");
            if is_loopback {
                Ok(())
            } else {
                Err(format!(
                    "TELEGRAM_API_BASE_URL must use https:// (http:// is only allowed for loopback, got {raw:?})"
                ))
            }
        }
        other => Err(format!(
            "unsupported scheme {other:?} in TELEGRAM_API_BASE_URL"
        )),
    }
}

/// Deliver a cron job report to Telegram (`telegram`, `telegram:<chat_id>`, or
/// `telegram:<chat_id>:<thread_id>`).
pub async fn deliver_cron_message(
    home: Option<&Path>,
    settings: &TelegramSettings,
    spec: &str,
    text: &str,
) -> Result<String, String> {
    let explicit = parse_telegram_delivery_spec(spec)?;
    let target = match explicit {
        Some(t) => t,
        None => resolve_home_channel(home, settings)?.ok_or_else(|| {
            "Telegram home channel is not configured (set TELEGRAM_HOME_CHANNEL or run /sethome in Telegram)"
                .to_owned()
        })?,
    };
    let client = TelegramClient::from_settings(settings)?;
    let ids = client
        .send_formatted_chunks(target.chat_id, target.thread_id, text, None, None)
        .await?;
    Ok(format!(
        "delivered to telegram:{} ({} msg)",
        target.display(),
        ids.len()
    ))
}

/// Split text into chunks of at most `max_chars` Unicode scalar values, preferring paragraph
/// (`\n\n`), newline (`\n`), and whitespace boundaries.
///
/// When `max_chunks` is `Some(cap)`, stops as soon as a `(cap + 1)`-th chunk would be needed and
/// returns `(chunks_so_far, true)` so callers can switch to an attachment without scanning the rest
/// of a multi-megabyte reply.
pub fn chunk_telegram_text_bounded(
    text: &str,
    max_chars: usize,
    max_chunks: Option<usize>,
) -> (Vec<String>, bool) {
    let limit = max_chars.max(1);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return (vec!["(empty response)".to_owned()], false);
    }
    let mut chunks = Vec::new();
    let mut remaining = trimmed;
    while !remaining.is_empty() {
        if let Some(cap) = max_chunks {
            if chunks.len() >= cap {
                return (chunks, true);
            }
        }
        let Some((byte_limit, _)) = remaining.char_indices().nth(limit) else {
            chunks.push(remaining.to_owned());
            break;
        };
        let window = &remaining[..byte_limit];
        let split_at = window
            .rfind("\n\n")
            .filter(|&i| i >= byte_limit / 3)
            .or_else(|| window.rfind('\n').filter(|&i| i >= byte_limit / 3))
            .or_else(|| window.rfind(' ').filter(|&i| i >= byte_limit / 2))
            .unwrap_or(byte_limit);
        let head = remaining[..split_at].trim_end();
        if !head.is_empty() {
            chunks.push(head.to_owned());
        }
        remaining = remaining[split_at..].trim_start();
    }
    if chunks.is_empty() {
        chunks.push(truncate_chars(trimmed, limit));
    }
    (chunks, false)
}

/// Split text into chunks of at most `max_chars` Unicode scalar values, preferring paragraph
/// (`\n\n`), newline (`\n`), and whitespace boundaries.
pub fn chunk_telegram_text(text: &str, max_chars: usize) -> Vec<String> {
    chunk_telegram_text_bounded(text, max_chars, None).0
}

pub fn truncate_chars(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        Some((idx, _)) => text[..idx].to_owned(),
        None => text.to_owned(),
    }
}

pub fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Convert common Markdown subset (fenced code blocks, inline code, `**bold**`) into valid
/// Telegram HTML, escaping all literal `<`, `>`, `&`.
pub fn markdown_to_telegram_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 32);
    let mut in_code_block = false;
    let mut first_line = true;
    for line in input.split('\n') {
        if !first_line {
            out.push('\n');
        }
        first_line = false;
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            if !in_code_block {
                out.push_str("<pre><code>");
                in_code_block = true;
            } else {
                out.push_str("</code></pre>");
                in_code_block = false;
            }
            continue;
        }
        if in_code_block {
            out.push_str(&escape_html(line));
            continue;
        }
        out.push_str(&format_inline_markdown(line));
    }
    if in_code_block {
        out.push_str("</code></pre>");
    }
    out
}

fn format_inline_markdown(line: &str) -> String {
    let mut out = String::with_capacity(line.len() + 16);
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '`' {
            if let Some(end) = chars[i + 1..].iter().position(|&c| c == '`') {
                let code: String = chars[i + 1..i + 1 + end].iter().collect();
                out.push_str("<code>");
                out.push_str(&escape_html(&code));
                out.push_str("</code>");
                i += end + 2;
                continue;
            }
        }
        if i + 1 < chars.len() && chars[i] == '*' && chars[i + 1] == '*' {
            let mut found = None;
            let mut j = i + 2;
            while j + 1 < chars.len() {
                if chars[j] == '*' && chars[j + 1] == '*' {
                    found = Some(j);
                    break;
                }
                j += 1;
            }
            if let Some(end) = found {
                let inner: String = chars[i + 2..end].iter().collect();
                if !inner.is_empty() {
                    out.push_str("<b>");
                    out.push_str(&escape_html(&inner));
                    out.push_str("</b>");
                    i = end + 2;
                    continue;
                }
            }
        }
        match chars[i] {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            other => out.push(other),
        }
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_telegram_delivery_targets_and_rejects_invalid() {
        assert_eq!(parse_telegram_delivery_spec("telegram").unwrap(), None);
        assert_eq!(
            parse_telegram_delivery_spec("telegram:-1001234567890").unwrap(),
            Some(TelegramTarget {
                chat_id: -1001234567890,
                thread_id: None
            })
        );
        assert_eq!(
            parse_telegram_delivery_spec("telegram:-1001234567890:42").unwrap(),
            Some(TelegramTarget {
                chat_id: -1001234567890,
                thread_id: Some(42)
            })
        );
        assert!(parse_telegram_delivery_spec("telegram:notanumber").is_err());
        assert!(parse_telegram_delivery_spec("telegram:123:0").is_err());
        assert!(parse_telegram_delivery_spec("slack:123").is_err());
    }

    #[test]
    fn chunks_long_messages_on_clean_boundaries() {
        let body = format!(
            "{}\n\n{}\n\n{}",
            "a".repeat(20),
            "b".repeat(20),
            "c".repeat(20)
        );
        let chunks = chunk_telegram_text(&body, 30);
        assert_eq!(chunks.len(), 3);
        assert!(chunks.iter().all(|c| c.chars().count() <= 30));
    }

    #[test]
    fn markdown_to_html_escapes_and_closes_code_fences() {
        let html =
            markdown_to_telegram_html("Hi **world** & `x < 1`\n```rust\nlet a = b < c;\n```");
        assert_eq!(
            html,
            "Hi <b>world</b> &amp; <code>x &lt; 1</code>\n<pre><code>\nlet a = b &lt; c;\n</code></pre>"
        );
        // Unclosed fence is still balanced.
        let unclosed = markdown_to_telegram_html("```\nfoo");
        assert!(unclosed.ends_with("</code></pre>"));
    }

    #[test]
    fn api_base_url_rejects_non_https_remote_hosts() {
        assert!(validate_api_base_url("https://api.telegram.org").is_ok());
        assert!(validate_api_base_url("http://127.0.0.1:8081").is_ok());
        assert!(validate_api_base_url("http://localhost:8081").is_ok());
        assert!(validate_api_base_url("http://evil.example.com").is_err());
    }

    #[tokio::test]
    async fn long_replies_over_eight_chunks_upload_markdown_document() {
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
            let body =
                r#"{"ok":true,"result":{"message_id":777,"chat":{"id":42,"type":"private"}}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            String::from_utf8_lossy(&req).into_owned()
        });

        let client = TelegramClient::new("test-token", format!("http://{addr}")).unwrap();
        let long_md = (0..10)
            .map(|i| format!("Section {i}: {}\n\n", "x".repeat(3800)))
            .collect::<String>();
        let ids = client
            .send_formatted_chunks(42, None, &long_md, None, None)
            .await
            .expect("send_document");
        assert_eq!(ids, vec![777]);
        let captured = server.await.expect("server");
        assert!(captured.starts_with("POST /bottest-token/sendDocument "));
        assert!(captured.contains("filename=\"response.md\""));
        assert!(captured.contains("Section 9:"));
    }

    #[test]
    fn chunking_handles_cyrillic_emoji_paragraphs_and_early_cap_exit() {
        let body = format!(
            "{}\n\n{}\n\n{}",
            "Привет 🚀 ".repeat(4),
            "Мир 🎉 ".repeat(4),
            "Финал ✨ ".repeat(4)
        );
        let chunks = chunk_telegram_text(&body, 36);
        assert_eq!(chunks.len(), 3);
        assert!(chunks.iter().all(|c| c.chars().count() <= 36));
        assert!(chunks[0].starts_with("Привет 🚀"));
        assert!(chunks[1].starts_with("Мир 🎉"));
        assert!(chunks[2].starts_with("Финал ✨"));

        // Exact cap fits without flagging exceeded; cap - 1 stops early and flags exceeded.
        let (exact, exceeded_exact) = chunk_telegram_text_bounded(&body, 36, Some(3));
        assert!(!exceeded_exact);
        assert_eq!(exact, chunks);

        let (capped, exceeded_cap) = chunk_telegram_text_bounded(&body, 36, Some(2));
        assert!(exceeded_cap);
        assert_eq!(capped.len(), 2);
        assert_eq!(capped, chunks[..2]);
    }

    #[tokio::test]
    async fn download_file_aborts_streaming_before_eof_when_limit_exceeded_without_metadata() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio::sync::oneshot;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (release_tx, release_rx) = oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            // 1) getFile omitting `file_size`.
            let (mut s1, _) = listener.accept().await.expect("accept getFile");
            let mut buf = [0u8; 2048];
            let _ = s1.read(&mut buf).await;
            let meta = r#"{"ok":true,"result":{"file_id":"f1","file_path":"docs/big.bin"}}"#;
            let resp1 = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{meta}",
                meta.len()
            );
            s1.write_all(resp1.as_bytes()).await.unwrap();
            drop(s1);

            // 2) File download omitting `Content-Length`, sending limit+1 bytes, and holding socket open.
            let (mut s2, _) = listener.accept().await.expect("accept file");
            let _ = s2.read(&mut buf).await;
            let headers = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
            s2.write_all(headers.as_bytes()).await.unwrap();
            let payload = vec![b'x'; 65];
            s2.write_all(b"41\r\n").await.unwrap();
            s2.write_all(&payload).await.unwrap();
            s2.write_all(b"\r\n").await.unwrap();
            s2.flush().await.unwrap();
            // Keep connection open until the test finishes checking that client already errored.
            let _ = release_rx.await;
        });

        let client = TelegramClient::new("test-token", format!("http://{addr}")).unwrap();
        let err = tokio::time::timeout(Duration::from_secs(3), client.download_file("f1", 64))
            .await
            .expect("client must reject oversized stream before server closes socket")
            .expect_err("expected size limit error");
        assert!(err.contains("exceeds size limit"), "unexpected err: {err}");
        let _ = release_tx.send(());
        server.await.unwrap();
    }
}
