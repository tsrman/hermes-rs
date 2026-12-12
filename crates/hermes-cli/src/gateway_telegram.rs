//! Telegram Bot API long-polling gateway adapter for `hsr gateway run`.
//!
//! Features:
//! - Fail-closed user allowlist (`TELEGRAM_ALLOWED_USERS`) + admin split (`allow_admin_from`)
//! - Group/supergroup mention gating (`require_mention`) & `free_response_channels`
//! - Per-chat and per-forum-topic persistent sessions (`state.db`) with per-chat serialization
//! - Slash commands: `/start`, `/help`, `/whoami`, `/new`, `/reset`, `/stop`, `/status`,
//!   `/model [name|reset]`, `/compress [focus]`, `/sethome`
//! - Throttled live streaming edits (`editMessageText`) + `typing` chat action heartbeat
//! - Inline keyboard callbacks for `clarify` and interactive tool `approval`
//! - Inbound photo & document downloads saved under `<profile>/cache/images/` and `<profile>/cache/documents/`

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use hermes_runtime::config::TelegramSettings;
use hermes_runtime::mcp::McpPool;
use hermes_runtime::stt::{guess_audio_mime, transcribe_bytes, SttSettings};
use hermes_runtime::telegram::{
    markdown_to_telegram_html, resolve_home_channel, save_home_channel, truncate_chars,
    TelegramClient, TelegramTarget, TgCallbackQuery, TgInlineKeyboardButton, TgMessage, TgUpdate,
    TELEGRAM_MAX_DOWNLOAD_BYTES,
};
use hermes_runtime::turn::{
    ApprovalAction, ApprovalDecision, ApprovalRequest, CompactionGuard, TurnEvent, TurnHistory,
};
use serde_json::Value;
use tokio::sync::{oneshot, Notify, Semaphore};

use crate::chat::{self, GatewayTurnStatus};
use crate::gateway::{write_session_link, SessionEntry, SessionStore};

const STREAM_EDIT_INTERVAL_MS: u64 = 1200;
const STREAM_DRAFT_MAX_CHARS: usize = 3900;
const TYPING_INTERVAL_SECS: u64 = 4;
const MAX_CONCURRENT_TG_TURNS: usize = 10;
const ALBUM_DEBOUNCE_MS: u64 = 500;
const TG_SHUTDOWN_DRAIN_SECS: u64 = 30;

struct ActiveTurn {
    cancel: Arc<AtomicBool>,
}

enum PendingPromptKind {
    Clarify {
        tx: oneshot::Sender<String>,
        choices: Vec<String>,
    },
    Approval {
        tx: oneshot::Sender<ApprovalDecision>,
    },
}

struct PendingPrompt {
    owner_user_id: i64,
    chat_id: i64,
    message_id: i64,
    kind: PendingPromptKind,
}

type PendingAlbums = Arc<StdMutex<HashMap<(i64, String), Vec<TgMessage>>>>;

#[derive(Clone)]
struct TelegramState {
    home: Option<PathBuf>,
    root: PathBuf,
    settings: TelegramSettings,
    stt: SttSettings,
    client: TelegramClient,
    bot_id: i64,
    bot_username: Option<String>,
    mcp_pool: Arc<McpPool>,
    sessions: Arc<StdMutex<SessionStore>>,
    model_overrides: Arc<StdMutex<HashMap<String, String>>>,
    muted_chats: Arc<StdMutex<HashMap<i64, Option<u64>>>>,
    pending_albums: PendingAlbums,
    active_turns: Arc<StdMutex<HashMap<String, ActiveTurn>>>,
    pending_prompts: Arc<StdMutex<HashMap<String, PendingPrompt>>>,
    prompt_seq: Arc<AtomicU64>,
    run_semaphore: Arc<Semaphore>,
}

impl TelegramState {
    fn session_key(chat_id: i64, thread_id: Option<i64>) -> String {
        match thread_id {
            Some(tid) => format!("tg:{chat_id}:topic:{tid}"),
            None => format!("tg:{chat_id}"),
        }
    }

    fn effective_session_thread_id(&self, chat_type: &str, thread_id: Option<i64>) -> Option<i64> {
        if chat_type == "private" && self.settings.dm_threads_shared {
            None
        } else {
            thread_id
        }
    }

    fn is_chat_muted(&self, chat_id: i64) -> bool {
        let now = unix_now_secs();
        let mut guard = self.muted_chats.lock().unwrap_or_else(|p| p.into_inner());
        match guard.get(&chat_id).copied() {
            None => false,
            Some(None) => true,
            Some(Some(until)) if until > now => true,
            Some(Some(_)) => {
                guard.remove(&chat_id);
                save_muted_chats(self.home.as_deref(), &guard);
                false
            }
        }
    }

    fn set_chat_mute(&self, chat_id: i64, until: Option<Option<u64>>) {
        let mut guard = self.muted_chats.lock().unwrap_or_else(|p| p.into_inner());
        match until {
            Some(expiry) => {
                guard.insert(chat_id, expiry);
            }
            None => {
                guard.remove(&chat_id);
            }
        }
        save_muted_chats(self.home.as_deref(), &guard);
    }

    fn get_model_override(&self, session_key: &str) -> Option<String> {
        self.model_overrides
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(session_key)
            .cloned()
    }

    fn set_model_override(&self, session_key: &str, model: Option<String>) {
        let mut guard = self
            .model_overrides
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        match model {
            Some(m) => {
                guard.insert(session_key.to_owned(), m);
            }
            None => {
                guard.remove(session_key);
            }
        }
    }

    fn clear_session(&self, session_key: &str) {
        {
            let mut sessions = self.sessions.lock().unwrap_or_else(|p| p.into_inner());
            let entry = sessions.get_or_create(session_key);
            let mut guard = entry.state.lock().unwrap_or_else(|p| p.into_inner());
            guard.history = TurnHistory::default();
            guard.db_session_id = None;
            guard.caller_compaction = None;
        }
        if let Some(home) = self.home.as_deref() {
            let links = home.join("cache").join("gateway_sessions");
            let digest = hermes_runtime::sha256_hex(session_key.as_bytes());
            let _ = std::fs::remove_file(links.join(format!("{digest}.json")));
        }
    }
}

fn offset_path(home: &Path) -> PathBuf {
    home.join("cache").join("telegram_offset.txt")
}

fn load_offset(home: Option<&Path>) -> Option<i64> {
    let path = offset_path(home?);
    std::fs::read_to_string(path)
        .ok()?
        .trim()
        .parse::<i64>()
        .ok()
}

fn save_offset(home: Option<&Path>, offset: i64) {
    let Some(home) = home else { return };
    let path = offset_path(home);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("txt.tmp");
    if std::fs::write(&tmp, offset.to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn mutes_path(home: &Path) -> PathBuf {
    home.join("cache").join("telegram_mutes.json")
}

fn load_muted_chats(home: Option<&Path>) -> HashMap<i64, Option<u64>> {
    let Some(home) = home else {
        return HashMap::new();
    };
    let Ok(bytes) = std::fs::read(mutes_path(home)) else {
        return HashMap::new();
    };
    let Ok(raw) = serde_json::from_slice::<HashMap<String, Option<u64>>>(&bytes) else {
        return HashMap::new();
    };
    let now = unix_now_secs();
    raw.into_iter()
        .filter_map(|(k, v)| {
            let id = k.parse::<i64>().ok()?;
            if v.is_some_and(|until| until <= now) {
                return None;
            }
            Some((id, v))
        })
        .collect()
}

fn save_muted_chats(home: Option<&Path>, mutes: &HashMap<i64, Option<u64>>) {
    let Some(home) = home else { return };
    let path = mutes_path(home);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let serialized: HashMap<String, Option<u64>> =
        mutes.iter().map(|(k, v)| (k.to_string(), *v)).collect();
    let Ok(body) = serde_json::to_vec_pretty(&serialized) else {
        return;
    };
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, body).is_ok() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        let _ = std::fs::rename(&tmp, &path);
    }
}

#[derive(Debug, PartialEq, Eq)]
enum MuteCommand {
    MuteIndefinite,
    MuteForSecs(u64),
    Unmute,
    Status,
}

fn parse_mute_arg(arg: &str) -> Result<MuteCommand, String> {
    let trimmed = arg.trim().to_ascii_lowercase();
    if trimmed.is_empty() || trimmed == "on" || trimmed == "forever" {
        return Ok(MuteCommand::MuteIndefinite);
    }
    if matches!(trimmed.as_str(), "off" | "unmute" | "0" | "clear" | "none") {
        return Ok(MuteCommand::Unmute);
    }
    if trimmed == "status" {
        return Ok(MuteCommand::Status);
    }
    let (num_str, multiplier) = if let Some(s) = trimmed.strip_suffix('s') {
        (s, 1u64)
    } else if let Some(s) = trimmed.strip_suffix('m') {
        (s, 60u64)
    } else if let Some(s) = trimmed.strip_suffix('h') {
        (s, 3600u64)
    } else if let Some(s) = trimmed.strip_suffix('d') {
        (s, 86_400u64)
    } else {
        (trimmed.as_str(), 60u64)
    };
    let n = num_str
        .trim()
        .parse::<u64>()
        .ok()
        .filter(|&v| v > 0)
        .ok_or_else(|| {
            "Invalid mute duration. Examples: `/mute`, `/mute 15m`, `/mute 2h`, `/mute off`."
                .to_owned()
        })?;
    Ok(MuteCommand::MuteForSecs(n.saturating_mul(multiplier)))
}

pub(crate) async fn serve_telegram(
    home: Option<PathBuf>,
    root: PathBuf,
    settings: TelegramSettings,
    stt: SttSettings,
    mcp_pool: Arc<McpPool>,
    shutdown: Arc<Notify>,
) -> Result<(), String> {
    let client = TelegramClient::from_settings(&settings)?;
    let me = client.get_me().await?;
    let username_display = me
        .username
        .as_deref()
        .map(|u| format!("@{u}"))
        .unwrap_or_else(|| format!("id:{}", me.id));
    eprintln!(
        "Hermes Telegram gateway connected as {username_display} (allowed_users={})",
        if settings.allowed_users.is_empty() {
            if settings.allow_all_users {
                "ALL".to_owned()
            } else {
                "NONE (fail-closed)".to_owned()
            }
        } else {
            settings.allowed_users.len().to_string()
        }
    );

    let state = TelegramState {
        home: home.clone(),
        root,
        settings: settings.clone(),
        stt,
        client: client.clone(),
        bot_id: me.id,
        bot_username: me.username,
        mcp_pool,
        sessions: Arc::new(StdMutex::new(SessionStore::from_profile(home.as_deref()))),
        model_overrides: Arc::new(StdMutex::new(HashMap::new())),
        muted_chats: Arc::new(StdMutex::new(load_muted_chats(home.as_deref()))),
        pending_albums: Arc::new(StdMutex::new(HashMap::new())),
        active_turns: Arc::new(StdMutex::new(HashMap::new())),
        pending_prompts: Arc::new(StdMutex::new(HashMap::new())),
        prompt_seq: Arc::new(AtomicU64::new(1)),
        run_semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_TG_TURNS)),
    };

    let mut offset = load_offset(home.as_deref());
    let mut backoff_secs = 1u64;

    loop {
        let poll = tokio::select! {
            biased;
            _ = shutdown.notified() => {
                // Drain in-flight turns gracefully before force-cancelling.
                let deadline = Instant::now() + Duration::from_secs(TG_SHUTDOWN_DRAIN_SECS);
                loop {
                    let remaining = state
                        .active_turns
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .len();
                    if remaining == 0 || Instant::now() >= deadline {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                let turns = state.active_turns.lock().unwrap_or_else(|p| p.into_inner());
                for active in turns.values() {
                    active.cancel.store(true, Ordering::SeqCst);
                }
                return Ok(());
            }
            res = client.get_updates(offset, settings.poll_timeout_secs) => res,
        };

        match poll {
            Ok(updates) => {
                backoff_secs = 1;
                for update in updates {
                    let next_offset = update.update_id.saturating_add(1);
                    if offset.is_none_or(|cur| next_offset > cur) {
                        offset = Some(next_offset);
                        save_offset(home.as_deref(), next_offset);
                    }
                    let st = state.clone();
                    tokio::spawn(async move {
                        handle_update(st, update).await;
                    });
                }
            }
            Err(err) => {
                eprintln!("Telegram polling error (retrying in {backoff_secs}s): {err}");
                tokio::select! {
                    biased;
                    _ = shutdown.notified() => return Ok(()),
                    _ = tokio::time::sleep(Duration::from_secs(backoff_secs)) => {}
                }
                backoff_secs = (backoff_secs * 2).min(30);
            }
        }
    }
}

async fn handle_update(state: TelegramState, update: TgUpdate) {
    if let Some(cb) = update.callback_query {
        handle_callback_query(state, cb).await;
        return;
    }
    if let Some(msg) = update.message {
        if let Some(group_id) = msg.media_group_id.clone() {
            let key = (msg.chat.id, group_id);
            let is_first = {
                let mut albums = state
                    .pending_albums
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                let entry = albums.entry(key.clone()).or_default();
                let first = entry.is_empty();
                entry.push(msg);
                first
            };
            if is_first {
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(ALBUM_DEBOUNCE_MS)).await;
                    let mut messages = state
                        .pending_albums
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .remove(&key)
                        .unwrap_or_default();
                    messages.sort_by_key(|m| m.message_id);
                    handle_messages_batch(state, messages).await;
                });
            }
            return;
        }
        handle_messages_batch(state, vec![msg]).await;
    }
}

async fn handle_callback_query(state: TelegramState, cb: TgCallbackQuery) {
    let user_id = cb.from.id;
    if !state.settings.is_user_allowed(user_id) {
        let _ = state
            .client
            .answer_callback_query(&cb.id, Some("Unauthorized"))
            .await;
        return;
    }
    let Some(data) = cb.data.as_deref() else {
        let _ = state.client.answer_callback_query(&cb.id, None).await;
        return;
    };
    let mut parts = data.splitn(3, ':');
    let kind = parts.next().unwrap_or("");
    let prompt_id = parts.next().unwrap_or("");
    let choice_raw = parts.next().unwrap_or("");

    let pending = {
        let mut guard = state
            .pending_prompts
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let allowed = guard
            .get(prompt_id)
            .is_some_and(|p| p.owner_user_id == user_id || state.settings.is_user_admin(user_id));
        if allowed {
            guard.remove(prompt_id)
        } else {
            None
        }
    };

    let Some(pending) = pending else {
        let _ = state
            .client
            .answer_callback_query(&cb.id, Some("Prompt already settled or unauthorized"))
            .await;
        return;
    };

    match (kind, pending.kind) {
        ("clarify", PendingPromptKind::Clarify { tx, choices }) => {
            let answer = if choice_raw == "skip" {
                String::new()
            } else if let Ok(idx) = choice_raw.parse::<usize>() {
                choices.get(idx).cloned().unwrap_or_default()
            } else {
                choice_raw.to_owned()
            };
            let label = if answer.is_empty() {
                "Skipped".to_owned()
            } else {
                format!("Selected: {answer}")
            };
            let _ = tx.send(answer);
            let _ = state
                .client
                .answer_callback_query(&cb.id, Some(&label))
                .await;
            let _ = state
                .client
                .edit_message_text(pending.chat_id, pending.message_id, &label, None, Some(&[]))
                .await;
        }
        ("approve", PendingPromptKind::Approval { tx }) => {
            let (decision, label) = if choice_raw == "allow" {
                (ApprovalDecision::Approved, "Approved")
            } else {
                (ApprovalDecision::Denied, "Denied")
            };
            let _ = tx.send(decision);
            let _ = state
                .client
                .answer_callback_query(&cb.id, Some(label))
                .await;
            let _ = state
                .client
                .edit_message_text(
                    pending.chat_id,
                    pending.message_id,
                    &format!("Decision: {label}"),
                    None,
                    Some(&[]),
                )
                .await;
        }
        _ => {
            let _ = state
                .client
                .answer_callback_query(&cb.id, Some("Invalid callback action"))
                .await;
        }
    }
}

async fn handle_messages_batch(state: TelegramState, messages: Vec<TgMessage>) {
    let Some(lead) = messages
        .iter()
        .find(|m| {
            m.text.as_deref().is_some_and(|t| !t.trim().is_empty())
                || m.caption.as_deref().is_some_and(|c| !c.trim().is_empty())
        })
        .or_else(|| messages.first())
    else {
        return;
    };
    let msg = lead.clone();
    let Some(sender) = msg.from.as_ref() else {
        return;
    };
    if sender.is_bot {
        return;
    }

    let user_id = sender.id;
    let chat_id = msg.chat.id;
    let thread_id = msg.message_thread_id;
    let session_thread_id = state.effective_session_thread_id(&msg.chat.chat_type, thread_id);
    let is_group = matches!(msg.chat.chat_type.as_str(), "group" | "supergroup");

    let mut captions: Vec<&str> = messages
        .iter()
        .filter_map(|m| m.text.as_deref().or(m.caption.as_deref()))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    captions.dedup();
    let combined_raw_text = captions.join("\n");
    let raw_text = combined_raw_text.as_str();

    // Allow `/whoami` even before allowlist setup so the owner can discover their numeric user ID.
    if is_command(raw_text, "whoami", state.bot_username.as_deref()) {
        let allowed = state.settings.is_user_allowed(user_id);
        let role = if state.settings.is_user_admin(user_id) {
            "admin"
        } else if allowed {
            "user"
        } else {
            "unauthorized"
        };
        let topic_line = thread_id
            .map(|t| format!("\nThread ID: `{t}`"))
            .unwrap_or_default();
        let reply =
            format!("User ID: `{user_id}`\nChat ID: `{chat_id}`{topic_line}\nRole: **{role}**");
        let _ = state
            .client
            .send_formatted_chunks(chat_id, thread_id, &reply, Some(msg.message_id), None)
            .await;
        return;
    }

    if !state.settings.is_user_allowed(user_id) {
        if !is_group {
            let notice = format!(
                "Unauthorized. Your Telegram user ID is `{user_id}`. Add it to `TELEGRAM_ALLOWED_USERS` (or `platforms.telegram.allowed_users`) to grant access."
            );
            let _ = state
                .client
                .send_formatted_chunks(chat_id, thread_id, &notice, Some(msg.message_id), None)
                .await;
        }
        return;
    }

    // Group/supergroup mention gating.
    let mut prompt_text = raw_text.to_owned();
    if is_group
        && state.settings.require_mention
        && !state.settings.free_response_channels.contains(&chat_id)
    {
        let replied_to_bot = msg
            .reply_to_message
            .as_ref()
            .and_then(|r| r.from.as_ref())
            .is_some_and(|u| u.id == state.bot_id);
        let mentioned = state.bot_username.as_deref().is_some_and(|uname| {
            let tag = format!("@{}", uname.to_ascii_lowercase());
            raw_text.to_ascii_lowercase().contains(&tag)
        });
        if !replied_to_bot && !mentioned {
            return;
        }
        if let Some(uname) = state.bot_username.as_deref() {
            prompt_text = strip_bot_mention(&prompt_text, uname);
        }
    }

    let session_key = TelegramState::session_key(chat_id, session_thread_id);

    // Handle slash commands (allowed even when muted so `/mute off` / `/unmute` work).
    if prompt_text.starts_with('/')
        && handle_slash_command(
            &state,
            user_id,
            chat_id,
            thread_id,
            is_group,
            msg.message_id,
            &session_key,
            &prompt_text,
        )
        .await
    {
        return;
    }

    // Silently ignore non-command traffic while the chat is muted.
    if state.is_chat_muted(chat_id) {
        return;
    }

    // Download inbound photos, documents, voice, and audio across all messages (supports albums).
    let mut media_notes = Vec::new();
    for item in &messages {
        if let Some(photo) = item.photo.last() {
            match download_media(&state, MediaCacheDir::Images, &photo.file_id, None).await {
                Ok(saved) => {
                    media_notes.push(format!(
                        "[User attached a photo saved at: {} — inspect it with vision_analyze]",
                        saved.display()
                    ));
                }
                Err(err) => {
                    media_notes.push(format!("[Failed downloading attached photo: {err}]"));
                }
            }
        }
        if let Some(doc) = item.document.as_ref() {
            match download_media(
                &state,
                MediaCacheDir::Documents,
                &doc.file_id,
                doc.file_name.as_deref(),
            )
            .await
            {
                Ok(saved) => {
                    let name = doc.file_name.as_deref().unwrap_or("document");
                    media_notes.push(format!(
                        "[User attached file '{}' saved at: {}]",
                        name,
                        saved.display()
                    ));
                }
                Err(err) => {
                    media_notes.push(format!("[Failed downloading attached file: {err}]"));
                }
            }
        }
        if let Some(voice) = item.voice.as_ref() {
            let mime = voice.mime_type.as_deref().unwrap_or("audio/ogg");
            handle_inbound_audio(
                &state,
                &voice.file_id,
                "voice.ogg",
                mime,
                "voice message",
                &mut media_notes,
            )
            .await;
        }
        if let Some(audio) = item.audio.as_ref() {
            let fname = audio.file_name.as_deref().unwrap_or("audio.mp3");
            let mime = audio
                .mime_type
                .as_deref()
                .unwrap_or_else(|| guess_audio_mime(fname));
            handle_inbound_audio(
                &state,
                &audio.file_id,
                fname,
                mime,
                "audio clip",
                &mut media_notes,
            )
            .await;
        }
    }

    if !media_notes.is_empty() {
        if prompt_text.is_empty() {
            prompt_text = format!(
                "{}\nPlease inspect the attached media and help the user.",
                media_notes.join("\n")
            );
        } else {
            prompt_text = format!("{}\n\n{prompt_text}", media_notes.join("\n"));
        }
    }

    if prompt_text.trim().is_empty() {
        return;
    }

    let session = {
        let mut sessions = state.sessions.lock().unwrap_or_else(|p| p.into_inner());
        sessions.get_or_create(&session_key)
    };
    run_telegram_turn(
        state,
        session,
        session_key,
        user_id,
        chat_id,
        thread_id,
        msg.message_id,
        prompt_text,
    )
    .await;
}

async fn handle_inbound_audio(
    state: &TelegramState,
    file_id: &str,
    default_name: &str,
    mime: &str,
    label: &str,
    media_notes: &mut Vec<String>,
) {
    let downloaded = state
        .client
        .download_file(file_id, TELEGRAM_MAX_DOWNLOAD_BYTES)
        .await;
    let (remote_path, bytes) = match downloaded {
        Ok(pair) => pair,
        Err(err) => {
            media_notes.push(format!("[Failed downloading {label}: {err}]"));
            return;
        }
    };
    let filename = Path::new(&remote_path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(default_name);

    if state.stt.enabled && state.stt.is_configured() {
        match transcribe_bytes(&state.stt, &bytes, filename, mime).await {
            Ok(transcript) => {
                media_notes.push(format!("[Voice transcript]: {transcript}"));
                return;
            }
            Err(err) => {
                if let Ok(saved) =
                    save_media_bytes(state, MediaCacheDir::Documents, filename, &bytes)
                {
                    media_notes.push(format!(
                        "[User sent a {label} saved at: {} (transcription failed: {err})]",
                        saved.display()
                    ));
                } else {
                    media_notes.push(format!(
                        "[User sent a {label}, transcription failed: {err}]"
                    ));
                }
                return;
            }
        }
    }

    match save_media_bytes(state, MediaCacheDir::Documents, filename, &bytes) {
        Ok(saved) => {
            let hint = if state.stt.enabled {
                "STT not configured; set GROQ_API_KEY, OPENAI_API_KEY, or stt.command"
            } else {
                "STT disabled via stt.enabled: false"
            };
            media_notes.push(format!(
                "[User sent a {label} saved at: {} ({hint})]",
                saved.display()
            ));
        }
        Err(err) => {
            media_notes.push(format!("[Failed saving {label}: {err}]"));
        }
    }
}

#[derive(Clone, Copy)]
enum MediaCacheDir {
    Documents,
    Images,
}

impl MediaCacheDir {
    fn subdir(self) -> &'static str {
        match self {
            Self::Documents => "documents",
            Self::Images => "images",
        }
    }
}

fn save_media_bytes(
    state: &TelegramState,
    dir: MediaCacheDir,
    raw_name: &str,
    bytes: &[u8],
) -> Result<PathBuf, String> {
    let media_dir = state
        .home
        .as_deref()
        .map(|h| h.join("cache").join(dir.subdir()))
        .unwrap_or_else(|| {
            std::env::temp_dir()
                .join("hermes-telegram-media")
                .join(dir.subdir())
        });
    std::fs::create_dir_all(&media_dir)
        .map_err(|e| format!("failed creating media dir {}: {e}", media_dir.display()))?;
    let safe_name: String = raw_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let seq = state.prompt_seq.fetch_add(1, Ordering::Relaxed);
    let dest = media_dir.join(format!("tg_{seq}_{safe_name}"));
    std::fs::write(&dest, bytes).map_err(|e| format!("failed writing {}: {e}", dest.display()))?;
    Ok(dest)
}

async fn download_media(
    state: &TelegramState,
    dir: MediaCacheDir,
    file_id: &str,
    preferred_name: Option<&str>,
) -> Result<PathBuf, String> {
    let (remote_path, bytes) = state
        .client
        .download_file(file_id, TELEGRAM_MAX_DOWNLOAD_BYTES)
        .await?;
    let raw_name = preferred_name
        .or_else(|| Path::new(&remote_path).file_name().and_then(|s| s.to_str()))
        .unwrap_or("attachment.bin");
    save_media_bytes(state, dir, raw_name, &bytes)
}

#[allow(clippy::too_many_arguments)]
async fn handle_slash_command(
    state: &TelegramState,
    user_id: i64,
    chat_id: i64,
    thread_id: Option<i64>,
    is_group: bool,
    reply_to: i64,
    session_key: &str,
    raw: &str,
) -> bool {
    let mut parts = raw.splitn(2, char::is_whitespace);
    let head = parts.next().unwrap_or("");
    let arg = parts.next().unwrap_or("").trim();
    let cmd_raw = head.trim_start_matches('/');
    let (cmd, target_bot) = match cmd_raw.split_once('@') {
        Some((c, b)) => (c.to_ascii_lowercase(), Some(b.to_ascii_lowercase())),
        None => (cmd_raw.to_ascii_lowercase(), None),
    };
    if let Some(target) = target_bot {
        if let Some(mine) = state.bot_username.as_deref() {
            if target != mine.to_ascii_lowercase() {
                return false;
            }
        }
    }

    let reply = match cmd.as_str() {
        "start" | "help" => "**Hermes Agent (Telegram Gateway)**\n\n\
             Commands:\n\
             `/help` — show this help\n\
             `/whoami` — show your Telegram user/chat ID and role\n\
             `/new` or `/reset` — start a fresh conversation in this chat\n\
             `/stop` — cancel the active turn\n\
             `/status` — show active model, session, and home channel\n\
             `/model [name|reset]` — view or switch model (admin)\n\
             `/compress [focus]` — compress saved conversation history\n\
             `/mute [15m|1h|off]` — pause or resume bot replies in this chat\n\
             `/sethome` — set this chat as the default cron delivery target (admin)"
            .to_owned(),
        "new" | "reset" => {
            if let Some(active) = state
                .active_turns
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(session_key)
            {
                active.cancel.store(true, Ordering::SeqCst);
            }
            state.clear_session(session_key);
            "Started a fresh session for this chat.".to_owned()
        }
        "stop" => {
            let cancelled = state
                .active_turns
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(session_key)
                .map(|a| {
                    a.cancel.store(true, Ordering::SeqCst);
                    true
                })
                .unwrap_or(false);
            if cancelled {
                "Stopping the active turn...".to_owned()
            } else {
                "No active turn is running in this chat.".to_owned()
            }
        }
        "status" => {
            let active = state
                .active_turns
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .contains_key(session_key);
            let db_id = {
                let mut sessions = state.sessions.lock().unwrap_or_else(|p| p.into_inner());
                let entry = sessions.get_or_create(session_key);
                let guard = entry.state.lock().unwrap_or_else(|p| p.into_inner());
                guard.db_session_id.clone()
            };
            let model = state
                .get_model_override(session_key)
                .unwrap_or_else(|| "(profile default)".to_owned());
            let home_ch = resolve_home_channel(state.home.as_deref(), &state.settings)
                .ok()
                .flatten()
                .map(|t| t.display())
                .unwrap_or_else(|| "(not set)".to_owned());
            format!(
                "Status: **{}**\nModel: `{}`\nSession: `{}`\nHome channel: `{}`",
                if active { "running" } else { "idle" },
                model,
                db_id.as_deref().unwrap_or("(new)"),
                home_ch
            )
        }
        "model" => {
            if arg.is_empty() {
                let current = state
                    .get_model_override(session_key)
                    .unwrap_or_else(|| "(profile default)".to_owned());
                format!("Current chat model: `{current}`")
            } else if !state.settings.is_user_admin(user_id) {
                "Only admins can switch the model.".to_owned()
            } else if arg.eq_ignore_ascii_case("reset") || arg.eq_ignore_ascii_case("default") {
                state.set_model_override(session_key, None);
                "Reset chat model to profile default.".to_owned()
            } else {
                state.set_model_override(session_key, Some(arg.to_owned()));
                format!("Switched chat model to `{arg}`.")
            }
        }
        "mute" => {
            if is_group && !state.settings.is_user_admin(user_id) {
                "Only admins can mute or unmute this group chat.".to_owned()
            } else {
                match parse_mute_arg(arg) {
                    Ok(MuteCommand::MuteIndefinite) => {
                        state.set_chat_mute(chat_id, Some(None));
                        "Chat muted indefinitely. Send `/mute off` (or `/unmute`) to resume replies."
                            .to_owned()
                    }
                    Ok(MuteCommand::MuteForSecs(secs)) => {
                        let until = unix_now_secs().saturating_add(secs);
                        state.set_chat_mute(chat_id, Some(Some(until)));
                        format!(
                            "Chat muted for {arg}. Send `/mute off` (or `/unmute`) to resume earlier."
                        )
                    }
                    Ok(MuteCommand::Unmute) => {
                        state.set_chat_mute(chat_id, None);
                        "Chat unmuted. Normal replies resumed.".to_owned()
                    }
                    Ok(MuteCommand::Status) => {
                        if state.is_chat_muted(chat_id) {
                            "This chat is currently **muted**. Send `/mute off` to resume."
                                .to_owned()
                        } else {
                            "This chat is **active** (not muted).".to_owned()
                        }
                    }
                    Err(msg) => msg,
                }
            }
        }
        "unmute" => {
            if is_group && !state.settings.is_user_admin(user_id) {
                "Only admins can unmute this group chat.".to_owned()
            } else {
                state.set_chat_mute(chat_id, None);
                "Chat unmuted. Normal replies resumed.".to_owned()
            }
        }
        "sethome" => {
            if !state.settings.is_user_admin(user_id) {
                "Only admins can set the home channel.".to_owned()
            } else if let Some(home) = state.home.as_deref() {
                let target = TelegramTarget { chat_id, thread_id };
                match save_home_channel(home, &target) {
                    Ok(()) => format!(
                        "Home channel set to `{}`. Cron jobs with `--deliver telegram` will deliver here.",
                        target.display()
                    ),
                    Err(err) => format!("Failed saving home channel: {err}"),
                }
            } else {
                "No profile home directory available to save home channel.".to_owned()
            }
        }
        "compress" | "compact" => {
            let db_id = {
                let mut sessions = state.sessions.lock().unwrap_or_else(|p| p.into_inner());
                let entry = sessions.get_or_create(session_key);
                let guard = entry.state.lock().unwrap_or_else(|p| p.into_inner());
                guard.db_session_id.clone()
            };
            match (state.home.as_deref(), db_id) {
                (Some(home), Some(sid)) => {
                    let model_override = state.get_model_override(session_key);
                    match chat::prepare_platform_request(
                        Some(home),
                        &state.root,
                        "telegram",
                        String::new(),
                        session_key.to_owned(),
                        None,
                        model_override,
                    ) {
                        Ok(req) => {
                            let guard = StdMutex::new(CompactionGuard::default());
                            let focus = (!arg.is_empty()).then_some(arg);
                            match chat::compress_session(home, &req, &sid, focus, &guard).await {
                                Ok(chat::ManualCompress::Applied { archived }) => format!(
                                    "Compressed session `{sid}` ({archived} messages archived)."
                                ),
                                Ok(
                                    chat::ManualCompress::Unchanged | chat::ManualCompress::Skipped,
                                ) => {
                                    format!("Session `{sid}` did not need compression.")
                                }
                                Err(err) => format!("Compression failed: {err}"),
                            }
                        }
                        Err(err) => format!("Compression setup failed: {err}"),
                    }
                }
                _ => "No saved conversation yet to compress.".to_owned(),
            }
        }
        _ => return false,
    };

    let _ = state
        .client
        .send_formatted_chunks(chat_id, thread_id, &reply, Some(reply_to), None)
        .await;
    true
}

#[allow(clippy::too_many_arguments)]
async fn run_telegram_turn(
    state: TelegramState,
    session: Arc<SessionEntry>,
    session_key: String,
    user_id: i64,
    chat_id: i64,
    thread_id: Option<i64>,
    reply_to: i64,
    input: String,
) {
    let _session_guard = session.lock.lock().await;
    let Ok(_run_permit) = state.run_semaphore.acquire().await else {
        return;
    };

    let cancel = Arc::new(AtomicBool::new(false));
    {
        state
            .active_turns
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(
                session_key.clone(),
                ActiveTurn {
                    cancel: Arc::clone(&cancel),
                },
            );
    }

    // Typing heartbeat while turn runs.
    let typing_done = Arc::new(Notify::new());
    let typing_handle = {
        let client = state.client.clone();
        let done = Arc::clone(&typing_done);
        tokio::spawn(async move {
            loop {
                let _ = client.send_chat_action(chat_id, thread_id, "typing").await;
                tokio::select! {
                    biased;
                    _ = done.notified() => break,
                    _ = tokio::time::sleep(Duration::from_secs(TYPING_INTERVAL_SECS)) => {}
                }
            }
        })
    };

    let model_override = state.get_model_override(&session_key);
    let request = match chat::prepare_platform_request(
        state.home.as_deref(),
        &state.root,
        "telegram",
        input,
        session_key.clone(),
        None,
        model_override,
    ) {
        Ok(req) => req,
        Err(err) => {
            typing_done.notify_one();
            let _ = typing_handle.await;
            state
                .active_turns
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&session_key);
            let _ = state
                .client
                .send_formatted_chunks(
                    chat_id,
                    thread_id,
                    &format!("Error: {err}"),
                    Some(reply_to),
                    None,
                )
                .await;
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

    // Optional live streaming editor task.
    let (draft_tx, mut draft_rx) = tokio::sync::mpsc::channel::<String>(128);
    let draft_msg_id: Arc<StdMutex<Option<i64>>> = Arc::new(StdMutex::new(None));
    let stream_edits = state.settings.stream_edits;
    let draft_task = if stream_edits {
        let client = state.client.clone();
        let draft_slot = Arc::clone(&draft_msg_id);
        Some(tokio::spawn(async move {
            let mut acc = String::new();
            let mut last_edit = Instant::now()
                .checked_sub(Duration::from_secs(10))
                .unwrap_or_else(Instant::now);
            let mut sent_len = 0usize;
            while let Some(delta) = draft_rx.recv().await {
                acc.push_str(&delta);
                if acc.len() == sent_len {
                    continue;
                }
                if last_edit.elapsed() < Duration::from_millis(STREAM_EDIT_INTERVAL_MS) {
                    continue;
                }
                let preview = truncate_chars(acc.trim(), STREAM_DRAFT_MAX_CHARS);
                if preview.is_empty() {
                    continue;
                }
                let existing = *draft_slot.lock().unwrap_or_else(|p| p.into_inner());
                match existing {
                    None => {
                        if let Ok(m) = client
                            .send_message(chat_id, thread_id, &preview, None, Some(reply_to), None)
                            .await
                        {
                            *draft_slot.lock().unwrap_or_else(|p| p.into_inner()) =
                                Some(m.message_id);
                            sent_len = acc.len();
                            last_edit = Instant::now();
                        }
                    }
                    Some(mid) => {
                        if client
                            .edit_message_text(chat_id, mid, &preview, None, None)
                            .await
                            .is_ok()
                        {
                            sent_len = acc.len();
                            last_edit = Instant::now();
                        }
                    }
                }
            }
        }))
    } else {
        None
    };

    let approve_state = state.clone();
    let approve_cancel = Arc::clone(&cancel);
    let turn_res = chat::run_gateway_turn(
        state.home.as_deref(),
        request,
        &mut history,
        &mut db_session_id,
        &mut caller_compaction,
        None,
        state.mcp_pool.as_ref(),
        cancel.as_ref(),
        move |event| {
            if stream_edits {
                if let TurnEvent::Text(delta) = event {
                    if !delta.is_empty() {
                        let _ = draft_tx.try_send(delta.to_owned());
                    }
                }
            }
        },
        move |req: ApprovalRequest| {
            let st = approve_state.clone();
            let c = Arc::clone(&approve_cancel);
            async move {
                handle_telegram_approval(st, user_id, chat_id, thread_id, reply_to, c, req).await
            }
        },
    )
    .await;

    // Stop streaming draft editor before sending final formatted message.
    if let Some(handle) = draft_task {
        let _ = handle.await;
    }
    typing_done.notify_one();
    let _ = typing_handle.await;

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
        let mut guard = session.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.history = history;
        guard.db_session_id = db_session_id;
        guard.caller_compaction = caller_compaction;
    }

    let final_text = match turn_res {
        Ok(res) => match res.status {
            GatewayTurnStatus::Completed => res.output,
            GatewayTurnStatus::Interrupted => {
                if res.output.trim().is_empty() {
                    "(Stopped)".to_owned()
                } else {
                    format!("{}\n\n_(stopped)_", res.output)
                }
            }
            GatewayTurnStatus::Failed(err) => format!("Error: {err}"),
        },
        Err(err) => format!("Error: {err}"),
    };

    let existing_draft = *draft_msg_id.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(mid) = existing_draft {
        let html = markdown_to_telegram_html(final_text.trim());
        if html.chars().count() <= 4096 {
            let edited = match state
                .client
                .edit_message_text(chat_id, mid, &html, Some("HTML"), None)
                .await
            {
                Ok(()) => true,
                Err(err) if err.contains("(400)") => state
                    .client
                    .edit_message_text(
                        chat_id,
                        mid,
                        &truncate_chars(final_text.trim(), 4096),
                        None,
                        None,
                    )
                    .await
                    .is_ok(),
                Err(_) => false,
            };
            if edited {
                return;
            }
        }
    }

    let _ = state
        .client
        .send_formatted_chunks(chat_id, thread_id, &final_text, Some(reply_to), None)
        .await;
}

async fn handle_telegram_approval(
    state: TelegramState,
    user_id: i64,
    chat_id: i64,
    thread_id: Option<i64>,
    reply_to: i64,
    cancel: Arc<AtomicBool>,
    req: ApprovalRequest,
) -> ApprovalDecision {
    if cancel.load(Ordering::SeqCst) {
        return ApprovalDecision::Denied;
    }
    let timeout_secs = u64::from(req.timeout_secs.max(1));

    if matches!(req.action, ApprovalAction::Clarify) {
        let questions: Vec<Value> = match serde_json::from_str(&req.content) {
            Ok(Value::Array(items)) if !items.is_empty() => items,
            _ => return ApprovalDecision::Unavailable,
        };
        let mut answers = serde_json::Map::new();
        for (idx, q) in questions.iter().enumerate() {
            if cancel.load(Ordering::SeqCst) {
                return ApprovalDecision::Denied;
            }
            let qid = q["qid"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| format!("q{idx}"));
            let text = q["question"].as_str().unwrap_or("").trim();
            if text.is_empty() {
                continue;
            }
            let choices: Vec<String> = q
                .get("choices")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            if choices.is_empty() {
                return ApprovalDecision::Unavailable;
            }
            let pid = format!("c{}", state.prompt_seq.fetch_add(1, Ordering::Relaxed));
            let mut rows: Vec<Vec<TgInlineKeyboardButton>> = choices
                .iter()
                .enumerate()
                .map(|(i, label)| {
                    vec![TgInlineKeyboardButton {
                        text: truncate_chars(label, 60),
                        callback_data: format!("clarify:{pid}:{i}"),
                    }]
                })
                .collect();
            rows.push(vec![TgInlineKeyboardButton {
                text: "Skip".to_owned(),
                callback_data: format!("clarify:{pid}:skip"),
            }]);
            let Ok(sent) = state
                .client
                .send_message(
                    chat_id,
                    thread_id,
                    &format!("Question: {text}"),
                    None,
                    Some(reply_to),
                    Some(&rows),
                )
                .await
            else {
                return ApprovalDecision::Unavailable;
            };
            let (tx, rx) = oneshot::channel::<String>();
            {
                state
                    .pending_prompts
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(
                        pid.clone(),
                        PendingPrompt {
                            owner_user_id: user_id,
                            chat_id,
                            message_id: sent.message_id,
                            kind: PendingPromptKind::Clarify { tx, choices },
                        },
                    );
            }
            match tokio::time::timeout(Duration::from_secs(timeout_secs), rx).await {
                Ok(Ok(ans)) => {
                    answers.insert(qid, Value::String(ans));
                }
                _ => {
                    state
                        .pending_prompts
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .remove(&pid);
                    return ApprovalDecision::TimedOut;
                }
            }
        }
        return ApprovalDecision::Answered(
            serde_json::json!({ "answers": answers, "outcome": "answered" }).to_string(),
        );
    }

    // Tool approval inline keyboard.
    let pid = format!("a{}", state.prompt_seq.fetch_add(1, Ordering::Relaxed));
    let action_name = match req.action {
        ApprovalAction::CreateFile => "Create file",
        ApprovalAction::ReplaceFile => "Edit file",
        ApprovalAction::RunCommand => "Run command",
        ApprovalAction::RunCode => "Run Python code",
        ApprovalAction::ManageSkills => "Modify skills",
        ApprovalAction::McpCall => "Call MCP tool",
        ApprovalAction::Clarify => "Clarify",
    };
    let preview = truncate_chars(&req.content, 800);
    let body = format!(
        "Approval required ({action_name})\nTarget: {}\n\n{preview}",
        req.target
    );
    let rows = vec![vec![
        TgInlineKeyboardButton {
            text: "Allow".to_owned(),
            callback_data: format!("approve:{pid}:allow"),
        },
        TgInlineKeyboardButton {
            text: "Deny".to_owned(),
            callback_data: format!("approve:{pid}:deny"),
        },
    ]];
    let Ok(sent) = state
        .client
        .send_message(chat_id, thread_id, &body, None, Some(reply_to), Some(&rows))
        .await
    else {
        return ApprovalDecision::Denied;
    };
    let (tx, rx) = oneshot::channel::<ApprovalDecision>();
    {
        state
            .pending_prompts
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(
                pid.clone(),
                PendingPrompt {
                    owner_user_id: user_id,
                    chat_id,
                    message_id: sent.message_id,
                    kind: PendingPromptKind::Approval { tx },
                },
            );
    }
    match tokio::time::timeout(Duration::from_secs(timeout_secs), rx).await {
        Ok(Ok(dec)) => dec,
        Ok(Err(_)) => ApprovalDecision::Denied,
        Err(_) => {
            state
                .pending_prompts
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&pid);
            let _ = state
                .client
                .edit_message_text(
                    chat_id,
                    sent.message_id,
                    "Approval timed out (denied).",
                    None,
                    Some(&[]),
                )
                .await;
            ApprovalDecision::TimedOut
        }
    }
}

fn is_command(text: &str, name: &str, bot_username: Option<&str>) -> bool {
    let Some(first) = text.split_whitespace().next() else {
        return false;
    };
    let Some(rest) = first.strip_prefix('/') else {
        return false;
    };
    match rest.split_once('@') {
        Some((cmd, target)) => {
            cmd.eq_ignore_ascii_case(name)
                && bot_username.is_none_or(|u| target.eq_ignore_ascii_case(u))
        }
        None => rest.eq_ignore_ascii_case(name),
    }
}

fn strip_bot_mention(text: &str, bot_username: &str) -> String {
    let needle = format!("@{}", bot_username.to_ascii_lowercase());
    let lower = text.to_ascii_lowercase();
    if let Some(pos) = lower.find(&needle) {
        let mut out = String::with_capacity(text.len());
        out.push_str(&text[..pos]);
        out.push_str(&text[pos + needle.len()..]);
        out.trim().to_owned()
    } else {
        text.trim().to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    async fn read_simple_http(stream: &mut tokio::net::TcpStream) -> Option<(String, Vec<u8>)> {
        let mut reader = BufReader::new(stream);
        let mut req_line = String::new();
        if reader.read_line(&mut req_line).await.ok()? == 0 {
            return None;
        }
        let path = req_line.split_whitespace().nth(1)?.to_owned();
        let mut content_len = 0usize;
        loop {
            let mut h = String::new();
            if reader.read_line(&mut h).await.ok()? == 0 {
                break;
            }
            if h == "\r\n" || h == "\n" {
                break;
            }
            if let Some((k, v)) = h.split_once(':') {
                if k.trim().eq_ignore_ascii_case("content-length") {
                    content_len = v.trim().parse().unwrap_or(0);
                }
            }
        }
        let mut body = vec![0u8; content_len];
        if content_len > 0 {
            reader.read_exact(&mut body).await.ok()?;
        }
        Some((path, body))
    }

    async fn write_simple_json(stream: &mut tokio::net::TcpStream, val: &Value) {
        let body = serde_json::to_vec(val).unwrap();
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(head.as_bytes()).await;
        let _ = stream.write_all(&body).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn telegram_gateway_allowlist_commands_chat_and_cron_delivery() {
        // 1. Mock OpenAI LLM server.
        let llm_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let llm_addr = llm_listener.local_addr().unwrap();
        let llm_calls = Arc::new(AtomicU64::new(0));
        let llm_calls_srv = Arc::clone(&llm_calls);
        let llm_task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = llm_listener.accept().await else {
                    break;
                };
                let counter = Arc::clone(&llm_calls_srv);
                tokio::spawn(async move {
                    let Some((path, body)) = read_simple_http(&mut stream).await else {
                        return;
                    };
                    if path.ends_with("/audio/transcriptions") {
                        write_simple_json(
                            &mut stream,
                            &serde_json::json!({"text": "Check server uptime"}),
                        )
                        .await;
                        return;
                    }
                    let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    let n = counter.fetch_add(1, Ordering::SeqCst);
                    let last_user = req["messages"]
                        .as_array()
                        .and_then(|arr| arr.iter().rev().find(|m| m["role"] == "user"))
                        .and_then(|m| m["content"].as_str())
                        .unwrap_or("");
                    let text = format!("Agent reply #{n}: {last_user}");
                    let is_stream = req["stream"].as_bool().unwrap_or(false);
                    if is_stream {
                        let sse = format!(
                            "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                            serde_json::json!({"choices": [{"index": 0, "delta": {"role": "assistant", "content": text}, "finish_reason": null}]}),
                            serde_json::json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]})
                        );
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            sse.len()
                        );
                        let _ = stream.write_all(head.as_bytes()).await;
                        let _ = stream.write_all(sse.as_bytes()).await;
                        let _ = stream.flush().await;
                    } else if path.ends_with("/getFile") {
                        write_simple_json(
                            &mut stream,
                            &serde_json::json!({
                                "ok": true,
                                "result": {"file_id": "voice_file_1", "file_path": "voice/voice_1.ogg", "file_size": 12}
                            }),
                        )
                        .await;
                    } else if path.contains("/file/bot") {
                        let audio = b"OGG_TEST_BIN";
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: audio/ogg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            audio.len()
                        );
                        let _ = stream.write_all(head.as_bytes()).await;
                        let _ = stream.write_all(audio).await;
                        let _ = stream.flush().await;
                    } else {
                        write_simple_json(
                            &mut stream,
                            &serde_json::json!({
                                "choices": [{"message": {"role": "assistant", "content": text}, "finish_reason": "stop"}],
                                "usage": {"prompt_tokens": 5, "completion_tokens": 5}
                            }),
                        )
                        .await;
                    }
                });
            }
        });

        // 2. Mock Telegram Bot API server.
        let tg_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tg_addr = tg_listener.local_addr().unwrap();
        let token = "123456:TEST_SECRET_TOKEN_XYZ";
        let queued_updates = Arc::new(StdMutex::new(VecDeque::<Value>::from(vec![
            // Unauthorized user DM -> rejected without invoking LLM.
            serde_json::json!({
                "update_id": 1,
                "message": {
                    "message_id": 10,
                    "from": {"id": 999, "is_bot": false, "first_name": "Mallory"},
                    "chat": {"id": 999, "type": "private"},
                    "text": "steal secrets"
                }
            }),
            // Unauthorized user /whoami -> reveals user ID.
            serde_json::json!({
                "update_id": 2,
                "message": {
                    "message_id": 11,
                    "from": {"id": 999, "is_bot": false, "first_name": "Mallory"},
                    "chat": {"id": 999, "type": "private"},
                    "text": "/whoami"
                }
            }),
            // Group message WITHOUT @mention -> ignored.
            serde_json::json!({
                "update_id": 3,
                "message": {
                    "message_id": 12,
                    "from": {"id": 101, "is_bot": false, "first_name": "Admin"},
                    "chat": {"id": -100555, "type": "supergroup", "title": "Team"},
                    "text": "casual chat without mention"
                }
            }),
            // Group message WITH @mention -> stripped & answered by agent.
            serde_json::json!({
                "update_id": 4,
                "message": {
                    "message_id": 13,
                    "from": {"id": 101, "is_bot": false, "first_name": "Admin"},
                    "chat": {"id": -100555, "type": "supergroup", "title": "Team"},
                    "text": "@hermes_test_bot hello group"
                }
            }),
            // Non-admin user tries /sethome -> rejected.
            serde_json::json!({
                "update_id": 5,
                "message": {
                    "message_id": 14,
                    "from": {"id": 202, "is_bot": false, "first_name": "Member"},
                    "chat": {"id": 202, "type": "private"},
                    "text": "/sethome"
                }
            }),
            // Admin sets home channel in a forum topic.
            serde_json::json!({
                "update_id": 6,
                "message": {
                    "message_id": 15,
                    "message_thread_id": 77,
                    "from": {"id": 101, "is_bot": false, "first_name": "Admin"},
                    "chat": {"id": -100555, "type": "supergroup", "title": "Team"},
                    "text": "@hermes_test_bot /sethome"
                }
            }),
            // Authorized user sends a voice note -> downloaded, transcribed via STT, answered by agent.
            serde_json::json!({
                "update_id": 7,
                "message": {
                    "message_id": 16,
                    "from": {"id": 101, "is_bot": false, "first_name": "Admin"},
                    "chat": {"id": 101, "type": "private"},
                    "voice": {"file_id": "voice_file_1", "duration": 3, "mime_type": "audio/ogg", "file_size": 12}
                }
            }),
        ])));
        let sent_messages = Arc::new(StdMutex::new(Vec::<Value>::new()));
        let updates_srv = Arc::clone(&queued_updates);
        let sent_srv = Arc::clone(&sent_messages);
        let next_msg_id = Arc::new(AtomicU64::new(1000));
        let next_msg_id_srv = Arc::clone(&next_msg_id);
        let tg_task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = tg_listener.accept().await else {
                    break;
                };
                let updates = Arc::clone(&updates_srv);
                let sent = Arc::clone(&sent_srv);
                let mid_gen = Arc::clone(&next_msg_id_srv);
                tokio::spawn(async move {
                    let Some((path, body)) = read_simple_http(&mut stream).await else {
                        return;
                    };
                    let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    if path.ends_with("/getMe") {
                        write_simple_json(
                            &mut stream,
                            &serde_json::json!({
                                "ok": true,
                                "result": {"id": 77777, "is_bot": true, "first_name": "Hermes", "username": "hermes_test_bot"}
                            }),
                        )
                        .await;
                    } else if path.ends_with("/getUpdates") {
                        let batch: Vec<Value> = {
                            let mut q = updates.lock().unwrap();
                            q.drain(..).collect()
                        };
                        if batch.is_empty() {
                            tokio::time::sleep(Duration::from_millis(80)).await;
                        }
                        write_simple_json(
                            &mut stream,
                            &serde_json::json!({"ok": true, "result": batch}),
                        )
                        .await;
                    } else if path.ends_with("/sendMessage") {
                        let mid = mid_gen.fetch_add(1, Ordering::SeqCst) as i64;
                        sent.lock().unwrap().push(req.clone());
                        write_simple_json(
                            &mut stream,
                            &serde_json::json!({
                                "ok": true,
                                "result": {
                                    "message_id": mid,
                                    "chat": {"id": req["chat_id"], "type": "private"},
                                    "text": req["text"]
                                }
                            }),
                        )
                        .await;
                    } else if path.ends_with("/getFile") {
                        write_simple_json(
                            &mut stream,
                            &serde_json::json!({
                                "ok": true,
                                "result": {"file_id": "voice_file_1", "file_path": "voice/voice_1.ogg", "file_size": 12}
                            }),
                        )
                        .await;
                    } else if path.contains("/file/bot") {
                        let audio = b"OGG_TEST_BIN";
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: audio/ogg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            audio.len()
                        );
                        let _ = stream.write_all(head.as_bytes()).await;
                        let _ = stream.write_all(audio).await;
                        let _ = stream.flush().await;
                    } else {
                        write_simple_json(
                            &mut stream,
                            &serde_json::json!({"ok": true, "result": true}),
                        )
                        .await;
                    }
                });
            }
        });

        // 3. Configure profile & run serve_telegram.
        let tmp = std::env::temp_dir().join(format!(
            "hsr-tg-test-{}-{}",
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

        let tg_settings = TelegramSettings {
            enabled: true,
            enabled_explicit: Some(true),
            bot_token: Some(token.to_owned()),
            allowed_users: vec![101, 202],
            admin_users: vec![101],
            allow_all_users: false,
            home_channel: None,
            require_mention: true,
            free_response_channels: Vec::new(),
            api_base_url: format!("http://{tg_addr}"),
            poll_timeout_secs: 1,
            stream_edits: false,
            dm_threads_shared: false,
        };

        let mut stt_settings = SttSettings::default();
        stt_settings.enabled = true;
        stt_settings.provider = "custom".to_owned();
        stt_settings.model = Some("whisper-1".to_owned());
        stt_settings.base_url = Some(format!("http://{llm_addr}/v1"));
        stt_settings.api_key = Some("dummy".to_owned());

        let shutdown = Arc::new(Notify::new());
        let bot_task = tokio::spawn(serve_telegram(
            Some(tmp.clone()),
            tmp.clone(),
            tg_settings.clone(),
            stt_settings,
            Arc::new(McpPool::new()),
            Arc::clone(&shutdown),
        ));

        // Wait until all 6 expected replies arrive.
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if sent_messages.lock().unwrap().len() >= 6 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        shutdown.notify_waiters();
        let _ = tokio::time::timeout(Duration::from_secs(5), bot_task).await;

        // Verify exact behaviors.
        assert_eq!(
            llm_calls.load(Ordering::SeqCst),
            2,
            "Only the @mentioned group message and the transcribed voice note should invoke the LLM"
        );
        let msgs = sent_messages.lock().unwrap().clone();
        assert_eq!(msgs.len(), 6, "expected 6 outbound messages: {msgs:?}");
        assert!(
            msgs.iter().any(|m| m["chat_id"] == 999
                && m["text"].as_str().unwrap_or("").contains("Unauthorized")),
            "unauthorized DM should be rejected: {msgs:?}"
        );
        assert!(
            msgs.iter().any(|m| m["chat_id"] == 999
                && m["text"].as_str().unwrap_or("").contains("999")
                && m["text"].as_str().unwrap_or("").contains("unauthorized")),
            "/whoami should report numeric user ID: {msgs:?}"
        );
        assert!(
            msgs.iter().any(|m| m["chat_id"] == -100555
                && m["text"].as_str().unwrap_or("").contains("hello group")),
            "group @mention should be stripped and answered: {msgs:?}"
        );
        assert!(
            msgs.iter().any(|m| m["chat_id"] == 101
                && m["text"]
                    .as_str()
                    .unwrap_or("")
                    .contains("Check server uptime")),
            "voice note should be transcribed via STT and answered: {msgs:?}"
        );
        assert!(
            msgs.iter()
                .any(|m| m["chat_id"] == 202
                    && m["text"].as_str().unwrap_or("").contains("Only admins")),
            "non-admin /sethome must be rejected: {msgs:?}"
        );
        assert!(
            msgs.iter().any(|m| m["chat_id"] == -100555
                && m["message_thread_id"] == 77
                && m["text"].as_str().unwrap_or("").contains("-100555:77")),
            "admin /sethome should persist chat + thread: {msgs:?}"
        );

        // 4. Verify cron delivery uses the persisted `/sethome` target (-100555:77).
        let delivered = hermes_runtime::telegram::deliver_cron_message(
            Some(&tmp),
            &tg_settings,
            "telegram",
            "Daily **digest** ok",
        )
        .await
        .unwrap();
        assert!(delivered.contains("-100555:77"), "{delivered}");
        let all_msgs = sent_messages.lock().unwrap();
        let cron_msg = all_msgs.last().unwrap();
        assert_eq!(cron_msg["chat_id"], -100555);
        assert_eq!(cron_msg["message_thread_id"], 77);
        assert!(
            cron_msg["text"]
                .as_str()
                .unwrap_or("")
                .contains("<b>digest</b>"),
            "cron delivery should format Markdown to Telegram HTML: {cron_msg}"
        );

        tg_task.abort();
        llm_task.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn telegram_attached_document_and_photo_are_readable_by_agent() {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let llm_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let llm_addr = llm_listener.local_addr().unwrap();
        let doc_tool_read_ok = Arc::new(AtomicBool::new(false));
        let photo_path_ok = Arc::new(AtomicBool::new(false));
        let doc_flag = Arc::clone(&doc_tool_read_ok);
        let photo_flag = Arc::clone(&photo_path_ok);

        // 1. Mock OpenAI server:
        //    - When user message references an attached document path, invoke `read_file` on it.
        //    - When tool result arrives with the document body, reply with DOC_VERIFIED.
        //    - When user message references an attached photo path, verify it is under cache/images.
        let llm_task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = llm_listener.accept().await else {
                    break;
                };
                let doc_flag = Arc::clone(&doc_flag);
                let photo_flag = Arc::clone(&photo_flag);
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
                    let _ = reader.read_exact(&mut body).await;
                    let json: Value = serde_json::from_slice(&body).unwrap_or_default();
                    let msgs = json["messages"].as_array().cloned().unwrap_or_default();

                    let has_multimodal_png = msgs
                        .last()
                        .and_then(|m| m["content"].as_array())
                        .is_some_and(|parts| {
                            parts.iter().any(|p| {
                                p["image_url"]["url"]
                                    .as_str()
                                    .is_some_and(|u| u.starts_with("data:image/png;base64,"))
                            })
                        });
                    let has_tool_result =
                        has_multimodal_png || msgs.last().is_some_and(|m| m["role"] == "tool");
                    let last_user = msgs
                        .iter()
                        .rev()
                        .find(|m| m["role"] == "user" && m["content"].is_string())
                        .and_then(|m| m["content"].as_str())
                        .unwrap_or("")
                        .to_owned();

                    let sse = if has_tool_result {
                        let tool_out = msgs
                            .iter()
                            .rev()
                            .find(|m| m["role"] == "tool")
                            .and_then(|m| m["content"].as_str())
                            .unwrap_or("");
                        let reply = if has_multimodal_png
                            && tool_out.contains("\"success\":true")
                            && tool_out.contains("image/png")
                        {
                            photo_flag.store(true, Ordering::SeqCst);
                            "PHOTO_VERIFIED: true".to_owned()
                        } else if tool_out.contains("SECRET_DOCUMENT_LINE_42") {
                            doc_flag.store(true, Ordering::SeqCst);
                            "DOC_VERIFIED: true".to_owned()
                        } else {
                            format!("TOOL_UNEXPECTED: {tool_out}")
                        };
                        let chunk = serde_json::json!({
                            "id": "chatcmpl-tool-2",
                            "object": "chat.completion.chunk",
                            "choices": [{"index": 0, "delta": {"content": reply}, "finish_reason": null}]
                        });
                        let done = serde_json::json!({
                            "id": "chatcmpl-tool-2",
                            "object": "chat.completion.chunk",
                            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]
                        });
                        format!("data: {chunk}\n\ndata: {done}\n\ndata: [DONE]\n\n")
                    } else if let Some(rest) = last_user.split("saved at: ").nth(1) {
                        let saved_path = rest
                            .split([']', '\n'])
                            .next()
                            .unwrap_or("")
                            .split(" — ")
                            .next()
                            .unwrap_or("")
                            .trim();
                        if last_user.contains("attached file 'notes.txt'") {
                            assert!(
                                saved_path.contains("cache/documents")
                                    || saved_path.contains("cache\\documents"),
                                "document must be saved in cache/documents, got: {saved_path}"
                            );
                            let args = serde_json::json!({"path": saved_path}).to_string();
                            let tc = serde_json::json!({
                                "id": "chatcmpl-doc-1",
                                "object": "chat.completion.chunk",
                                "choices": [{
                                    "index": 0,
                                    "delta": {
                                        "tool_calls": [{
                                            "index": 0,
                                            "id": "call_read_doc_1",
                                            "type": "function",
                                            "function": {"name": "read_file", "arguments": args}
                                        }]
                                    },
                                    "finish_reason": null
                                }]
                            });
                            let done = serde_json::json!({
                                "id": "chatcmpl-doc-1",
                                "object": "chat.completion.chunk",
                                "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]
                            });
                            format!("data: {tc}\n\ndata: {done}\n\ndata: [DONE]\n\n")
                        } else {
                            assert!(
                                saved_path.contains("cache/images")
                                    || saved_path.contains("cache\\images"),
                                "photo must be saved in cache/images, got: {saved_path}"
                            );
                            let args = serde_json::json!({
                                "image_url": saved_path,
                                "question": "Describe this photo"
                            })
                            .to_string();
                            let tc = serde_json::json!({
                                "id": "chatcmpl-photo-1",
                                "object": "chat.completion.chunk",
                                "choices": [{
                                    "index": 0,
                                    "delta": {
                                        "tool_calls": [{
                                            "index": 0,
                                            "id": "call_vision_1",
                                            "type": "function",
                                            "function": {"name": "vision_analyze", "arguments": args}
                                        }]
                                    },
                                    "finish_reason": null
                                }]
                            });
                            let done = serde_json::json!({
                                "id": "chatcmpl-photo-1",
                                "object": "chat.completion.chunk",
                                "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]
                            });
                            format!("data: {tc}\n\ndata: {done}\n\ndata: [DONE]\n\n")
                        }
                    } else {
                        let chunk = serde_json::json!({
                            "id": "chatcmpl-fallback",
                            "object": "chat.completion.chunk",
                            "choices": [{"index": 0, "delta": {"content": "UNEXPECTED"}, "finish_reason": "stop"}]
                        });
                        format!("data: {chunk}\n\ndata: [DONE]\n\n")
                    };

                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                        sse.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.flush().await;
                });
            }
        });

        // 2. Mock Telegram Bot API server delivering a document and a photo.
        let tg_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tg_addr = tg_listener.local_addr().unwrap();
        let sent_messages: Arc<StdMutex<Vec<Value>>> = Arc::new(StdMutex::new(Vec::new()));
        let sent_clone = Arc::clone(&sent_messages);
        let delivered = Arc::new(AtomicBool::new(false));
        let delivered_clone = Arc::clone(&delivered);
        let token = "222222:DOC_TEST_TOKEN";
        let tg_task = tokio::spawn(async move {
            let mut next_mid = 200i64;
            loop {
                let Ok((mut stream, _)) = tg_listener.accept().await else {
                    break;
                };
                let sent = Arc::clone(&sent_clone);
                let delivered = Arc::clone(&delivered_clone);
                next_mid += 1;
                let mid = next_mid;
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
                    let _ = reader.read_exact(&mut body).await;
                    let req_json: Value = serde_json::from_slice(&body).unwrap_or_default();

                    if path.ends_with("/getMe") {
                        write_simple_json(
                            &mut stream,
                            &serde_json::json!({
                                "ok": true,
                                "result": {"id": 888, "is_bot": true, "first_name": "HermesDoc", "username": "hermesdocbot"}
                            }),
                        )
                        .await;
                    } else if path.ends_with("/getUpdates") {
                        if !delivered.swap(true, Ordering::SeqCst) {
                            write_simple_json(
                                &mut stream,
                                &serde_json::json!({
                                    "ok": true,
                                    "result": [
                                        {
                                            "update_id": 1001,
                                            "message": {
                                                "message_id": 1,
                                                "from": {"id": 101, "is_bot": false, "first_name": "Owner"},
                                                "chat": {"id": 101, "type": "private"},
                                                "caption": "Read this document",
                                                "document": {"file_id": "doc_1", "file_name": "notes.txt", "mime_type": "text/plain"}
                                            }
                                        },
                                        {
                                            "update_id": 1002,
                                            "message": {
                                                "message_id": 2,
                                                "from": {"id": 101, "is_bot": false, "first_name": "Owner"},
                                                "chat": {"id": 101, "type": "private"},
                                                "caption": "Inspect this photo",
                                                "photo": [{"file_id": "photo_1", "width": 1, "height": 1}]
                                            }
                                        }
                                    ]
                                }),
                            )
                            .await;
                        } else {
                            tokio::time::sleep(Duration::from_millis(80)).await;
                            write_simple_json(
                                &mut stream,
                                &serde_json::json!({"ok": true, "result": []}),
                            )
                            .await;
                        }
                    } else if path.ends_with("/getFile") {
                        let fid = req_json["file_id"].as_str().unwrap_or("");
                        let fpath = if fid == "doc_1" {
                            "documents/notes.txt"
                        } else {
                            "photos/sample.png"
                        };
                        write_simple_json(
                            &mut stream,
                            &serde_json::json!({
                                "ok": true,
                                "result": {"file_id": fid, "file_path": fpath, "file_size": 24}
                            }),
                        )
                        .await;
                    } else if path.contains("/file/bot") {
                        let bytes: &[u8] = if path.contains("notes.txt") {
                            b"SECRET_DOCUMENT_LINE_42\n"
                        } else {
                            // Minimal 1x1 PNG header
                            b"\x89PNG\r\n\x1a\n"
                        };
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            bytes.len()
                        );
                        let _ = stream.write_all(head.as_bytes()).await;
                        let _ = stream.write_all(bytes).await;
                        let _ = stream.flush().await;
                    } else if path.ends_with("/sendMessage") {
                        sent.lock().unwrap().push(req_json);
                        write_simple_json(
                            &mut stream,
                            &serde_json::json!({"ok": true, "result": {"message_id": mid}}),
                        )
                        .await;
                    } else {
                        write_simple_json(
                            &mut stream,
                            &serde_json::json!({"ok": true, "result": true}),
                        )
                        .await;
                    }
                });
            }
        });

        // 3. Profile dir and SEPARATE workspace dir so profile protection is actively exercised.
        let base = std::env::temp_dir().join(format!(
            "hsr-tg-media-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let home_dir = base.join("profile");
        let work_dir = base.join("workspace");
        std::fs::create_dir_all(&home_dir).unwrap();
        std::fs::create_dir_all(&work_dir).unwrap();
        std::fs::write(
            home_dir.join("config.yaml"),
            format!(
                "model:\n  default: mock-model\n  base_url: http://{llm_addr}/v1\n  api_key: dummy\n"
            ),
        )
        .unwrap();

        let tg_settings = TelegramSettings {
            enabled: true,
            enabled_explicit: Some(true),
            bot_token: Some(token.to_owned()),
            allowed_users: vec![101],
            admin_users: vec![101],
            allow_all_users: false,
            home_channel: None,
            require_mention: true,
            free_response_channels: Vec::new(),
            api_base_url: format!("http://{tg_addr}"),
            poll_timeout_secs: 1,
            stream_edits: false,
            dm_threads_shared: false,
        };

        let shutdown = Arc::new(Notify::new());
        let bot_task = tokio::spawn(serve_telegram(
            Some(home_dir.clone()),
            work_dir.clone(),
            tg_settings,
            SttSettings::default(),
            Arc::new(McpPool::new()),
            Arc::clone(&shutdown),
        ));

        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if sent_messages.lock().unwrap().len() >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        shutdown.notify_waiters();
        let _ = tokio::time::timeout(Duration::from_secs(5), bot_task).await;

        let msgs = sent_messages.lock().unwrap().clone();
        assert!(
            doc_tool_read_ok.load(Ordering::SeqCst),
            "read_file must succeed on Telegram document cached in <profile>/cache/documents; replies: {msgs:?}"
        );
        assert!(
            photo_path_ok.load(Ordering::SeqCst),
            "vision_analyze must succeed on Telegram photo cached in <profile>/cache/images; replies: {msgs:?}"
        );
        assert!(
            msgs.iter().any(|m| m["text"]
                .as_str()
                .unwrap_or("")
                .contains("DOC_VERIFIED: true")),
            "expected DOC_VERIFIED: true reply, got: {msgs:?}"
        );
        assert!(
            msgs.iter().any(|m| m["text"]
                .as_str()
                .unwrap_or("")
                .contains("PHOTO_VERIFIED: true")),
            "expected PHOTO_VERIFIED: true reply, got: {msgs:?}"
        );

        // Verify the cached photo resides in <profile>/cache/images (readable by vision_analyze).
        let image_files: Vec<PathBuf> = std::fs::read_dir(home_dir.join("cache").join("images"))
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .collect();
        assert_eq!(image_files.len(), 1, "expected 1 cached image");

        tg_task.abort();
        llm_task.abort();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn mute_command_parses_durations_and_persists_across_reloads() {
        assert_eq!(parse_mute_arg("").unwrap(), MuteCommand::MuteIndefinite);
        assert_eq!(
            parse_mute_arg("10m").unwrap(),
            MuteCommand::MuteForSecs(600)
        );
        assert_eq!(
            parse_mute_arg("2h").unwrap(),
            MuteCommand::MuteForSecs(7200)
        );
        assert_eq!(parse_mute_arg("30s").unwrap(), MuteCommand::MuteForSecs(30));
        assert_eq!(
            parse_mute_arg("1d").unwrap(),
            MuteCommand::MuteForSecs(86_400)
        );
        assert_eq!(parse_mute_arg("off").unwrap(), MuteCommand::Unmute);
        assert_eq!(parse_mute_arg("status").unwrap(), MuteCommand::Status);
        assert!(parse_mute_arg("bogus").is_err());

        let dir = std::env::temp_dir().join(format!("hermes-tg-mute-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let mut mutes = HashMap::new();
        mutes.insert(1001, None);
        mutes.insert(1002, Some(unix_now_secs() + 3600));
        mutes.insert(1003, Some(1)); // expired
        save_muted_chats(Some(&dir), &mutes);

        let reloaded = load_muted_chats(Some(&dir));
        assert_eq!(reloaded.get(&1001), Some(&None));
        assert!(reloaded.contains_key(&1002));
        assert!(
            !reloaded.contains_key(&1003),
            "expired mutes should be pruned"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dm_threads_shared_normalizes_private_thread_ids_only() {
        let settings = TelegramSettings {
            dm_threads_shared: true,
            ..TelegramSettings::default()
        };
        let client = TelegramClient::new("tok", "http://127.0.0.1:9").unwrap();
        let state = TelegramState {
            home: None,
            root: PathBuf::from("."),
            settings,
            stt: SttSettings::default(),
            client,
            bot_id: 1,
            bot_username: None,
            mcp_pool: Arc::new(McpPool::new()),
            sessions: Arc::new(StdMutex::new(SessionStore::from_profile(None))),
            model_overrides: Arc::new(StdMutex::new(HashMap::new())),
            muted_chats: Arc::new(StdMutex::new(HashMap::new())),
            pending_albums: Arc::new(StdMutex::new(HashMap::new())),
            active_turns: Arc::new(StdMutex::new(HashMap::new())),
            pending_prompts: Arc::new(StdMutex::new(HashMap::new())),
            prompt_seq: Arc::new(AtomicU64::new(1)),
            run_semaphore: Arc::new(Semaphore::new(1)),
        };
        assert_eq!(state.effective_session_thread_id("private", Some(99)), None);
        assert_eq!(
            state.effective_session_thread_id("supergroup", Some(99)),
            Some(99)
        );
    }
}
