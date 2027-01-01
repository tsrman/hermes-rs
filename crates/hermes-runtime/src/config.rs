//! Profile-scoped settings for the CLI.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::browser_cdp::BrowserSettings;
use crate::mcp::McpServerConfig;
use crate::memory_tool::MemorySettings;
use crate::prompt::PromptSettings;
use crate::providers::profiles;
use crate::tool_policy::ToolPolicy;
use crate::web_tools::WebSettings;

pub use crate::compaction::{
    merge_summary_into_tail_row, plan_summary_placement, CompactionBlockReason, CompactionGuard,
    CompactionSettings, SummaryPlacement,
};

mod edit;
pub use edit::{
    ensure_profile_scaffold, set_config_value, set_env_value, ProfileScaffoldReport,
    PROFILE_DIRECTORIES,
};

pub(crate) fn truthy(value: &serde_yaml::Value, default: bool) -> bool {
    use serde_yaml::Value;
    match value {
        Value::Null => default,
        Value::Bool(value) => *value,
        Value::String(value) => matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        Value::Number(value) => value.as_f64().is_some_and(|number| number != 0.0),
        Value::Mapping(value) => !value.is_empty(),
        Value::Sequence(value) => !value.is_empty(),
        Value::Tagged(tag) => truthy(&tag.value, default),
    }
}

/// `security.redact_phone_numbers: false`, the only value that lets the assistant's reply keep its
/// phone numbers; any other value, or a missing key, keeps them masked, as the reference does.
/// The reference reads YAML 1.1, where `no`, `off` and `n` (in any of their usual cases) are the
/// boolean false; the parser here gives those words as strings, so they count when unquoted. A
/// quoted `'no'` cannot be told from them, and the reference would keep it masked.
pub fn keeps_phone_numbers(config: &serde_yaml::Value) -> bool {
    use serde_yaml::Value;
    match &config["security"]["redact_phone_numbers"] {
        Value::Bool(flag) => !flag,
        Value::String(word) => matches!(
            word.as_str(),
            "no" | "No" | "NO" | "off" | "Off" | "OFF" | "n" | "N"
        ),
        _ => false,
    }
}

/// Interactive console UI mode (`ui.mode` in `config.yaml` or `HERMES_UI`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum UiModeSetting {
    #[default]
    Auto,
    Inline,
    Tui,
    Plain,
}

impl UiModeSetting {
    pub fn parse_lossy(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "inline" | "stream" | "repl" => Some(Self::Inline),
            "tui" | "fullscreen" | "full" => Some(Self::Tui),
            "plain" | "off" | "none" => Some(Self::Plain),
            _ => None,
        }
    }

    pub fn from_config(config: &serde_yaml::Value, secrets: &HashMap<String, String>) -> Self {
        let env_val = std::env::var("HERMES_UI")
            .ok()
            .or_else(|| secrets.get("HERMES_UI").cloned())
            .filter(|v| !v.trim().is_empty());
        if let Some(parsed) = env_val.as_deref().and_then(Self::parse_lossy) {
            return parsed;
        }
        config
            .get("ui")
            .and_then(|ui| ui.get("mode"))
            .and_then(serde_yaml::Value::as_str)
            .and_then(Self::parse_lossy)
            .unwrap_or(Self::Auto)
    }
}

/// `display.show_reasoning`: whether what the model thought between its steps stays on the screen.
/// Off by default, as in the reference.
pub fn shows_reasoning(home: Option<&Path>) -> bool {
    home.and_then(|home| read_config(&home.join("config.yaml")).ok())
        .is_some_and(|config| config["display"]["show_reasoning"].as_bool() == Some(true))
}

/// Display tuning for resumed-session recaps (`display.resume_*`).
#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct ResumeDisplaySettings {
    /// `"full"` (default) shows the recent dialogue recap; `"minimal"` shows only the header line.
    pub minimal: bool,
    /// Number of user/assistant exchanges to show (default `10`).
    pub exchanges: usize,
    /// Max characters per user message preview (default `300`).
    pub max_user_chars: usize,
    /// Max characters per older assistant message preview (default `200`).
    pub max_assistant_chars: usize,
    /// Max lines per older assistant message preview (default `3`).
    pub max_assistant_lines: usize,
    /// Skip assistant turns that only called tools and produced no text (default `true`).
    pub skip_tool_only: bool,
}

impl Default for ResumeDisplaySettings {
    fn default() -> Self {
        Self {
            minimal: false,
            exchanges: 10,
            max_user_chars: 300,
            max_assistant_chars: 200,
            max_assistant_lines: 3,
            skip_tool_only: true,
        }
    }
}

impl ResumeDisplaySettings {
    pub fn from_config(config: &serde_yaml::Value) -> Self {
        let mut out = Self::default();
        let Some(display) = config.get("display") else {
            return out;
        };
        if let Some(mode) = display
            .get("resume_display")
            .and_then(serde_yaml::Value::as_str)
        {
            out.minimal = mode.trim().eq_ignore_ascii_case("minimal");
        }
        let positive = |key: &str| {
            display
                .get(key)
                .and_then(serde_yaml::Value::as_u64)
                .and_then(|v| usize::try_from(v).ok())
                .filter(|&v| v > 0)
        };
        if let Some(v) = positive("resume_exchanges") {
            out.exchanges = v;
        }
        if let Some(v) = positive("resume_max_user_chars") {
            out.max_user_chars = v;
        }
        if let Some(v) = positive("resume_max_assistant_chars") {
            out.max_assistant_chars = v;
        }
        if let Some(v) = positive("resume_max_assistant_lines") {
            out.max_assistant_lines = v;
        }
        if let Some(v) = display.get("resume_skip_tool_only") {
            out.skip_tool_only = truthy(v, true);
        }
        out
    }
}

/// Terminal OSC 7501 (program status) and OSC 7577 (session resume) reporting settings
/// (`display.program_status`, `display.program_resume`).
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct TerminalOscSettings {
    /// Emit OSC 7501 terminal status hints (`idle`, `working`, `blocked`, `done`, `error`).
    pub status: bool,
    /// Emit OSC 7577 session resume command hints for multiplexers/terminals.
    pub resume: bool,
}

impl Default for TerminalOscSettings {
    fn default() -> Self {
        Self {
            status: true,
            resume: true,
        }
    }
}

impl TerminalOscSettings {
    pub fn from_config(config: &serde_yaml::Value) -> Self {
        let mut out = Self::default();
        let Some(display) = config.get("display") else {
            return out;
        };
        if let Some(v) = display.get("program_status") {
            out.status = truthy(v, true);
        }
        if let Some(v) = display.get("program_resume") {
            out.resume = truthy(v, true);
        }
        out
    }
}

/// Default per-read HTTP timeout for LLM provider requests (seconds).
/// Matches the OpenAI Python SDK default (10 minutes) so slow reasoning models and
/// non-streaming endpoints do not abort prematurely, while stalled sockets still time out.
pub const DEFAULT_MODEL_TIMEOUT_SECS: u64 = 600;

fn parse_timeout_str(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(n) = trimmed.parse::<u64>() {
        return (n > 0).then_some(n);
    }
    let f = trimmed.parse::<f64>().ok()?;
    if f.is_finite() && f > 0.0 && f <= (u64::MAX as f64) {
        Some(f.ceil() as u64)
    } else {
        None
    }
}

fn parse_timeout_secs(value: &serde_yaml::Value) -> Option<u64> {
    match value {
        serde_yaml::Value::Number(n) => {
            if let Some(u) = n.as_u64() {
                return (u > 0).then_some(u);
            }
            let f = n.as_f64()?;
            if f.is_finite() && f > 0.0 && f <= (u64::MAX as f64) {
                Some(f.ceil() as u64)
            } else {
                None
            }
        }
        serde_yaml::Value::String(s) => parse_timeout_str(s),
        _ => None,
    }
}

fn env_model_timeout_secs(secrets: &HashMap<String, String>) -> Option<u64> {
    [
        "HERMES_MODEL_TIMEOUT",
        "HERMES_API_TIMEOUT",
        "OPENAI_TIMEOUT",
    ]
    .into_iter()
    .find_map(|var| {
        std::env::var(var)
            .ok()
            .or_else(|| secrets.get(var).cloned())
            .as_deref()
            .and_then(parse_timeout_str)
    })
}

/// Prompt cache TTL lifecycle policy (`prompt_caching.cache_ttl`, upstream `#156101`).
/// - `Auto` (default): 1 hour for interactive conversations, 5 minutes for one-shot / cron / subagents.
/// - `Minutes5`: always 5 minutes.
/// - `Hour1`: always 1 hour.
/// - `Off`: disable prompt caching hints.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptCacheTtl {
    #[default]
    Auto,
    Minutes5,
    Hour1,
    Off,
}

impl PromptCacheTtl {
    pub fn from_config(config: &serde_yaml::Value) -> Self {
        let Some(section) = config.get("prompt_caching") else {
            return Self::Auto;
        };
        if section.get("enabled").is_some_and(|v| !truthy(v, true)) {
            return Self::Off;
        }
        match section.get("cache_ttl") {
            None | Some(serde_yaml::Value::Null) => Self::Auto,
            Some(serde_yaml::Value::Bool(false)) => Self::Off,
            Some(serde_yaml::Value::Bool(true)) => Self::Auto,
            Some(serde_yaml::Value::String(raw)) => {
                match raw.trim().to_ascii_lowercase().as_str() {
                    "auto" | "" => Self::Auto,
                    "5m" | "300" | "300s" | "short" => Self::Minutes5,
                    "1h" | "60m" | "3600" | "3600s" | "long" => Self::Hour1,
                    "off" | "none" | "false" | "0" | "disabled" => Self::Off,
                    _ => Self::Auto,
                }
            }
            Some(serde_yaml::Value::Number(n)) => match n.as_u64() {
                Some(0) => Self::Off,
                Some(secs) if secs >= 3600 => Self::Hour1,
                Some(_) => Self::Minutes5,
                None => Self::Auto,
            },
            _ => Self::Auto,
        }
    }

    /// Resolved prompt cache TTL in seconds (`None` when disabled).
    pub fn ttl_secs(self, interactive: bool) -> Option<u64> {
        match self {
            Self::Auto => Some(if interactive { 3600 } else { 300 }),
            Self::Minutes5 => Some(300),
            Self::Hour1 => Some(3600),
            Self::Off => None,
        }
    }

    /// Anthropic `cache_control.ttl` wire value (`"5m"`, `"1h"`, or `None` when disabled).
    pub fn anthropic_ttl(self, interactive: bool) -> Option<&'static str> {
        match self {
            Self::Auto => Some(if interactive { "1h" } else { "5m" }),
            Self::Minutes5 => Some("5m"),
            Self::Hour1 => Some("1h"),
            Self::Off => None,
        }
    }
}

pub struct ChatSettings {
    /// Interactive console UI mode (`ui.mode` / `HERMES_UI`).
    pub ui_mode: UiModeSetting,
    /// Resumed-session dialogue recap settings (`display.resume_*`).
    pub resume_display: ResumeDisplaySettings,
    /// Terminal OSC 7501 / OSC 7577 status & resume hint settings (`display.program_*`).
    pub terminal_osc: TerminalOscSettings,
    /// Whether OpenAI Chat Completions requests use SSE streaming (`display.streaming`, fallback
    /// `streaming.enabled`; default `true`).
    pub streaming: bool,
    /// Prompt caching TTL policy (`prompt_caching.cache_ttl`; default `Auto`).
    pub prompt_cache_ttl: PromptCacheTtl,
    /// `security.redact_phone_numbers: false`: the assistant's reply keeps its phone numbers.
    pub keep_phone_numbers: bool,
    /// `agent.stall_guards` (default `true`): identical-call loop notices/stubbing and
    /// continue-intent / degenerate-final re-prompts.
    pub stall_guards: bool,
    /// `agent.intent_ack_continuation` (default `"auto"`): governs degenerate-final re-prompting.
    pub intent_ack_continuation: crate::stall_guards::IntentAckContinuation,
    /// `agent.reasoning_effort`, `agent.reasoning_overrides` and `agent.text_verbosity`.
    pub reasoning: crate::reasoning::ReasoningSettings,
    pub model: Option<String>,
    pub provider: &'static str,
    /// Use the OpenAI Responses API instead of Chat Completions.
    pub responses: bool,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    /// `model.api_key` from config.yaml.
    pub config_api_key: Option<String>,
    /// `HERMES_REDACT_SECRETS` (environment or profile `.env`), else `security.redact_secrets`;
    /// on unless it says otherwise.
    pub redact_secrets: bool,
    /// `prefill_messages_file` (environment `HERMES_PREFILL_MESSAGES_FILE` first), as written.
    pub prefill_file: Option<String>,
    /// `model.provider` named an entry of `providers:`.
    pub named_custom: bool,
    /// `auxiliary.compression`: where the compression summary is made.
    pub compression_route: AuxiliaryRoute,
    /// `auxiliary.vision`: optional dedicated model route for `vision_analyze`.
    pub vision_route: AuxiliaryRoute,
    /// `delegation.model/provider/base_url/api_key/api_mode`: the route of subagents.
    pub delegation_route: AuxiliaryRoute,
    /// `model.default_headers`.
    pub default_headers: Vec<(String, String)>,
    /// `providers` / `custom_providers` entries that may carry an `extra_body`.
    pub custom_providers: Vec<CustomProvider>,
    /// Config keys that look like request-body or reasoning settings but are not read there
    /// (see `misplaced_endpoint_keys`); reported as startup warnings.
    pub misplaced_keys: Vec<String>,
    /// `model_overrides`: context windows by provider and model.
    pub model_overrides: ModelOverrides,
    /// `model.timeout`, else named provider's `timeout`, else `timeouts.model` / `timeouts.api`,
    /// else `HERMES_MODEL_TIMEOUT` / `HERMES_API_TIMEOUT` / `OPENAI_TIMEOUT` (seconds).
    /// Defaults to [`DEFAULT_MODEL_TIMEOUT_SECS`] when unset.
    pub model_timeout_secs: Option<u64>,
    pub api_max_attempts: u32,
    pub max_turns: u32,
    pub fallbacks: Vec<FallbackSettings>,
    pub prompt: PromptSettings,
    pub compression: CompactionSettings,
    pub approval_timeout_secs: u32,
    pub terminal_local: bool,
    pub terminal_env: crate::terminal::TerminalSettings,
    pub approvals: crate::approval_policy::ApprovalSettings,
    pub delegation: crate::delegation::DelegationSettings,
    /// `clarify.timeout`, else `agent.clarify_timeout`, else 90; 0 or less waits without limit.
    pub clarify_timeout_secs: u32,
    pub mcp_servers: Vec<McpServerConfig>,
    /// `tool_budget.mcp_result_size_chars` (default 50,000, capped at 100,000): spillover threshold.
    pub mcp_result_size_chars: usize,
    pub web: WebSettings,
    pub browser: BrowserSettings,
    pub memory: MemorySettings,
    pub vision: crate::vision_tool::VisionSettings,
    pub image_gen: crate::image_gen::ImageGenSettings,
    pub tts: crate::tts_tool::TtsSettings,
    pub stt: crate::stt::SttSettings,
    pub x_search: crate::x_search::XSearchSettings,
    pub tools: ToolPolicy,
    /// `agent.image_input_mode: "text"` — keep tool-returned images as text metadata instead of
    /// attaching raw multimodal image blocks to the conversation (model uses `vision_analyze`).
    pub image_input_mode_text: bool,
    /// `platforms.api_server` HTTP Runs/OpenAI API settings for `hsr gateway run`.
    pub api_server: ApiServerSettings,
    /// `platforms.telegram` Telegram Bot gateway & cron delivery settings.
    pub telegram: TelegramSettings,
    /// `platforms.discord` Discord Bot gateway & cron delivery settings.
    pub discord: DiscordSettings,
    /// `platforms.slack` Slack Socket Mode gateway & cron delivery settings.
    pub slack: SlackSettings,
    pub vertex: crate::providers::vertex::VertexSettings,
    pub bedrock: crate::providers::bedrock::BedrockSettings,
    openai_api_key: Option<String>,
    openai_base_url: Option<String>,
    /// The profile `.env` values, for the keys of named providers.
    secrets: HashMap<String, String>,
    anthropic_api_key: Option<String>,
    anthropic_base_url: Option<String>,
}

/// `platforms.api_server`: local HTTP Runs API listener used by `hsr gateway run`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApiServerSettings {
    pub enabled: bool,
    /// `Some(false)` when `platforms.api_server.enabled` was explicitly disabled in `config.yaml`.
    pub enabled_explicit: Option<bool>,
    pub host: String,
    pub port: u16,
    pub key: Option<String>,
    /// Model name advertised on `GET /v1/models` and default OpenAI response `model` field.
    pub model_name: String,
    /// Allowed browser `Origin` headers (empty = reject all cross-origin requests).
    pub cors_origins: Vec<String>,
    /// Additional allowed HTTP `Host` header hostnames/IPs (e.g. LAN DNS names behind a proxy).
    pub allowed_hosts: Vec<String>,
}

impl Default for ApiServerSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            enabled_explicit: None,
            host: "127.0.0.1".to_owned(),
            port: 8642,
            key: None,
            model_name: "hermes-agent".to_owned(),
            cors_origins: Vec::new(),
            allowed_hosts: Vec::new(),
        }
    }
}

impl ApiServerSettings {
    pub fn from_config(config: &serde_yaml::Value, secrets: &HashMap<String, String>) -> Self {
        let section = config
            .get("platforms")
            .and_then(|p| p.get("api_server"))
            .unwrap_or(&serde_yaml::Value::Null);
        let extra = section.get("extra").unwrap_or(&serde_yaml::Value::Null);
        let str_opt = |key: &str| {
            extra
                .get(key)
                .or_else(|| section.get(key))
                .and_then(serde_yaml::Value::as_str)
                .map(|s| expand_env(s, secrets))
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        };
        let host = str_opt("host")
            .or_else(|| {
                std::env::var("API_SERVER_HOST")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            })
            .or_else(|| {
                secrets
                    .get("API_SERVER_HOST")
                    .filter(|s| !s.trim().is_empty())
                    .cloned()
            })
            .unwrap_or_else(|| "127.0.0.1".to_owned());
        let port = extra
            .get("port")
            .or_else(|| section.get("port"))
            .and_then(|v| {
                v.as_u64()
                    .and_then(|n| u16::try_from(n).ok())
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u16>().ok()))
            })
            .or_else(|| {
                std::env::var("API_SERVER_PORT")
                    .ok()
                    .and_then(|s| s.trim().parse::<u16>().ok())
            })
            .or_else(|| {
                secrets
                    .get("API_SERVER_PORT")
                    .and_then(|s| s.trim().parse::<u16>().ok())
            })
            .filter(|&p| p > 0)
            .unwrap_or(8642);
        let key = str_opt("key")
            .or_else(|| {
                std::env::var("API_SERVER_KEY")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            })
            .or_else(|| {
                secrets
                    .get("API_SERVER_KEY")
                    .filter(|s| !s.trim().is_empty())
                    .cloned()
            });
        let model_name = str_opt("model_name")
            .or_else(|| {
                std::env::var("API_SERVER_MODEL_NAME")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            })
            .or_else(|| {
                secrets
                    .get("API_SERVER_MODEL_NAME")
                    .filter(|s| !s.trim().is_empty())
                    .cloned()
            })
            .unwrap_or_else(|| "hermes-agent".to_owned());
        let enabled_val = section.get("enabled").filter(|v| !v.is_null());
        let enabled_explicit = enabled_val.map(|v| truthy(v, false));
        let enabled_env = std::env::var("API_SERVER_ENABLED")
            .ok()
            .or_else(|| secrets.get("API_SERVER_ENABLED").cloned())
            .map(|v| truthy(&serde_yaml::Value::String(v), false));
        let enabled = enabled_explicit.or(enabled_env).unwrap_or(false);
        let mut cors_origins = Vec::new();
        let raw_origins = extra
            .get("cors_origins")
            .or_else(|| section.get("cors_origins"));
        match raw_origins {
            Some(serde_yaml::Value::Sequence(items)) => {
                for item in items {
                    if let Some(s) = item.as_str() {
                        let expanded = expand_env(s, secrets);
                        let trimmed = expanded.trim();
                        if !trimmed.is_empty() {
                            cors_origins.push(trimmed.to_owned());
                        }
                    }
                }
            }
            Some(serde_yaml::Value::String(s)) => {
                for part in expand_env(s, secrets).split(',') {
                    let trimmed = part.trim();
                    if !trimmed.is_empty() {
                        cors_origins.push(trimmed.to_owned());
                    }
                }
            }
            _ => {}
        }
        if cors_origins.is_empty() {
            if let Some(env_val) = std::env::var("API_SERVER_CORS_ORIGINS")
                .ok()
                .or_else(|| secrets.get("API_SERVER_CORS_ORIGINS").cloned())
            {
                for part in env_val.split(',') {
                    let trimmed = part.trim();
                    if !trimmed.is_empty() {
                        cors_origins.push(trimmed.to_owned());
                    }
                }
            }
        }
        let mut allowed_hosts = Vec::new();
        let raw_hosts = extra
            .get("allowed_hosts")
            .or_else(|| section.get("allowed_hosts"));
        match raw_hosts {
            Some(serde_yaml::Value::Sequence(items)) => {
                for item in items {
                    if let Some(s) = item.as_str() {
                        let expanded = expand_env(s, secrets);
                        let trimmed = expanded.trim();
                        if !trimmed.is_empty() {
                            allowed_hosts.push(trimmed.to_owned());
                        }
                    }
                }
            }
            Some(serde_yaml::Value::String(s)) => {
                for part in expand_env(s, secrets).split(',') {
                    let trimmed = part.trim();
                    if !trimmed.is_empty() {
                        allowed_hosts.push(trimmed.to_owned());
                    }
                }
            }
            _ => {}
        }
        if allowed_hosts.is_empty() {
            if let Some(env_val) = std::env::var("API_SERVER_ALLOWED_HOSTS")
                .ok()
                .or_else(|| secrets.get("API_SERVER_ALLOWED_HOSTS").cloned())
            {
                for part in env_val.split(',') {
                    let trimmed = part.trim();
                    if !trimmed.is_empty() {
                        allowed_hosts.push(trimmed.to_owned());
                    }
                }
            }
        }
        Self {
            enabled,
            enabled_explicit,
            host,
            port,
            key,
            model_name,
            cors_origins,
            allowed_hosts,
        }
    }
}

/// `platforms.telegram`: Telegram Bot gateway & cron delivery settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TelegramSettings {
    pub enabled: bool,
    /// `Some(false)` when `platforms.telegram.enabled` was explicitly disabled in `config.yaml`.
    pub enabled_explicit: Option<bool>,
    pub bot_token: Option<String>,
    /// Numeric Telegram user IDs allowed to interact with the bot (empty = fail-closed unless `allow_all_users`).
    pub allowed_users: Vec<i64>,
    /// Numeric Telegram user IDs permitted to run admin slash commands (`/model`, `/sethome`).
    /// Empty means all `allowed_users` are treated as admins.
    pub admin_users: Vec<i64>,
    /// Explicit opt-in to allow any Telegram user when `allowed_users` is empty (default `false`).
    pub allow_all_users: bool,
    /// Default target chat (or `chat_id:thread_id`) for cron delivery (`TELEGRAM_HOME_CHANNEL`).
    pub home_channel: Option<String>,
    /// In group/supergroup chats, require `@bot_username` mention or direct reply (default `true`).
    pub require_mention: bool,
    /// Group chat IDs where the bot replies without requiring an explicit mention.
    pub free_response_channels: Vec<i64>,
    /// Telegram Bot API base URL (defaults to `https://api.telegram.org`).
    pub api_base_url: String,
    /// Long-polling timeout for `getUpdates` in seconds (default `30`, clamped `1..=60`).
    pub poll_timeout_secs: u64,
    /// Stream partial output via throttled `editMessageText` calls (default `true`).
    pub stream_edits: bool,
    /// When `platforms.telegram.dm_threads: "shared"`, share one conversation session across all
    /// private DM threads for a user instead of splitting sessions per `message_thread_id`.
    pub dm_threads_shared: bool,
}

impl Default for TelegramSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            enabled_explicit: None,
            bot_token: None,
            allowed_users: Vec::new(),
            admin_users: Vec::new(),
            allow_all_users: false,
            home_channel: None,
            require_mention: true,
            free_response_channels: Vec::new(),
            api_base_url: "https://api.telegram.org".to_owned(),
            poll_timeout_secs: 30,
            stream_edits: true,
            dm_threads_shared: false,
        }
    }
}

impl TelegramSettings {
    pub fn from_config(config: &serde_yaml::Value, secrets: &HashMap<String, String>) -> Self {
        let section = config
            .get("platforms")
            .and_then(|p| p.get("telegram"))
            .unwrap_or(&serde_yaml::Value::Null);
        let extra = section.get("extra").unwrap_or(&serde_yaml::Value::Null);

        let str_opt = |key: &str| {
            extra
                .get(key)
                .or_else(|| section.get(key))
                .and_then(serde_yaml::Value::as_str)
                .map(|s| expand_env(s, secrets))
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        };
        let env_opt = |name: &str| {
            std::env::var(name)
                .ok()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| secrets.get(name).filter(|s| !s.trim().is_empty()).cloned())
        };
        let parse_i64_list = |keys: &[&str], env_names: &[&str]| -> Vec<i64> {
            let mut out = Vec::new();
            for key in keys {
                let raw = extra.get(*key).or_else(|| section.get(*key));
                match raw {
                    Some(serde_yaml::Value::Sequence(items)) => {
                        for item in items {
                            if let Some(n) = item.as_i64() {
                                out.push(n);
                            } else if let Some(s) = item.as_str() {
                                for part in expand_env(s, secrets).split(',') {
                                    if let Ok(n) = part.trim().parse::<i64>() {
                                        out.push(n);
                                    }
                                }
                            }
                        }
                    }
                    Some(serde_yaml::Value::Number(n)) => {
                        if let Some(id) = n.as_i64() {
                            out.push(id);
                        }
                    }
                    Some(serde_yaml::Value::String(s)) => {
                        for part in expand_env(s, secrets).split(',') {
                            if let Ok(n) = part.trim().parse::<i64>() {
                                out.push(n);
                            }
                        }
                    }
                    _ => {}
                }
                if !out.is_empty() {
                    break;
                }
            }
            if out.is_empty() {
                for env_name in env_names {
                    if let Some(val) = env_opt(env_name) {
                        for part in val.split(',') {
                            if let Ok(n) = part.trim().parse::<i64>() {
                                out.push(n);
                            }
                        }
                    }
                    if !out.is_empty() {
                        break;
                    }
                }
            }
            out.sort_unstable();
            out.dedup();
            out
        };

        let bot_token = str_opt("bot_token")
            .or_else(|| str_opt("token"))
            .or_else(|| env_opt("TELEGRAM_BOT_TOKEN"));

        let enabled_val = section.get("enabled").filter(|v| !v.is_null());
        let enabled_explicit = enabled_val.map(|v| truthy(v, false));
        let enabled_env =
            env_opt("TELEGRAM_ENABLED").map(|v| truthy(&serde_yaml::Value::String(v), false));
        let enabled = enabled_explicit
            .or(enabled_env)
            .unwrap_or_else(|| bot_token.is_some());

        let allowed_users = parse_i64_list(
            &["allowed_users", "allow_from"],
            &["TELEGRAM_ALLOWED_USERS"],
        );
        let admin_users = parse_i64_list(
            &["allow_admin_from", "admin_users"],
            &["TELEGRAM_ADMIN_USERS", "TELEGRAM_ALLOW_ADMIN_FROM"],
        );
        let allow_all_users = extra
            .get("allow_all_users")
            .or_else(|| section.get("allow_all_users"))
            .filter(|v| !v.is_null())
            .map(|v| truthy(v, false))
            .or_else(|| {
                env_opt("TELEGRAM_ALLOW_ALL_USERS")
                    .map(|v| truthy(&serde_yaml::Value::String(v), false))
            })
            .unwrap_or(false);

        let home_channel = extra
            .get("home_channel")
            .or_else(|| section.get("home_channel"))
            .and_then(|v| {
                v.as_str()
                    .map(|s| expand_env(s, secrets).trim().to_owned())
                    .or_else(|| v.as_i64().map(|n| n.to_string()))
            })
            .filter(|s| !s.is_empty())
            .or_else(|| env_opt("TELEGRAM_HOME_CHANNEL"));

        let require_mention = extra
            .get("require_mention")
            .or_else(|| section.get("require_mention"))
            .filter(|v| !v.is_null())
            .map(|v| truthy(v, true))
            .or_else(|| {
                env_opt("TELEGRAM_REQUIRE_MENTION")
                    .map(|v| truthy(&serde_yaml::Value::String(v), true))
            })
            .unwrap_or(true);

        let free_response_channels = parse_i64_list(
            &["free_response_channels", "free_response_chats"],
            &[
                "TELEGRAM_FREE_RESPONSE_CHANNELS",
                "TELEGRAM_FREE_RESPONSE_CHATS",
            ],
        );

        let api_base_url = str_opt("api_base_url")
            .or_else(|| env_opt("TELEGRAM_API_BASE_URL"))
            .unwrap_or_else(|| "https://api.telegram.org".to_owned())
            .trim_end_matches('/')
            .to_owned();

        let poll_timeout_secs = extra
            .get("poll_timeout")
            .or_else(|| section.get("poll_timeout"))
            .and_then(|v| {
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
            })
            .unwrap_or(30)
            .clamp(1, 60);

        let stream_edits = extra
            .get("stream_edits")
            .or_else(|| section.get("stream_edits"))
            .filter(|v| !v.is_null())
            .map(|v| truthy(v, true))
            .unwrap_or(true);

        let dm_threads_shared = str_opt("dm_threads")
            .or_else(|| env_opt("TELEGRAM_DM_THREADS"))
            .is_some_and(|v| v.eq_ignore_ascii_case("shared"));

        Self {
            enabled,
            enabled_explicit,
            bot_token,
            allowed_users,
            admin_users,
            allow_all_users,
            home_channel,
            require_mention,
            free_response_channels,
            api_base_url,
            poll_timeout_secs,
            stream_edits,
            dm_threads_shared,
        }
    }

    pub fn is_user_allowed(&self, user_id: i64) -> bool {
        if self.allowed_users.is_empty() {
            return self.allow_all_users;
        }
        self.allowed_users.contains(&user_id)
    }

    pub fn is_user_admin(&self, user_id: i64) -> bool {
        if !self.is_user_allowed(user_id) {
            return false;
        }
        if self.admin_users.is_empty() {
            return !self.allow_all_users;
        }
        self.admin_users.contains(&user_id)
    }
}

/// `platforms.discord`: Discord Bot gateway & cron delivery settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscordSettings {
    pub enabled: bool,
    pub enabled_explicit: Option<bool>,
    pub bot_token: Option<String>,
    pub allowed_users: Vec<String>,
    pub admin_users: Vec<String>,
    pub allow_all_users: bool,
    pub home_channel: Option<String>,
    pub require_mention: bool,
    pub free_response_channels: Vec<String>,
    pub api_base_url: String,
    pub gateway_url: Option<String>,
}

impl Default for DiscordSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            enabled_explicit: None,
            bot_token: None,
            allowed_users: Vec::new(),
            admin_users: Vec::new(),
            allow_all_users: false,
            home_channel: None,
            require_mention: true,
            free_response_channels: Vec::new(),
            api_base_url: "https://discord.com/api/v10".to_owned(),
            gateway_url: None,
        }
    }
}

impl DiscordSettings {
    pub fn from_config(config: &serde_yaml::Value, secrets: &HashMap<String, String>) -> Self {
        let section = config
            .get("platforms")
            .and_then(|p| p.get("discord"))
            .unwrap_or(&serde_yaml::Value::Null);
        let extra = section.get("extra").unwrap_or(&serde_yaml::Value::Null);
        let str_opt = |key: &str| {
            extra
                .get(key)
                .or_else(|| section.get(key))
                .and_then(|v| {
                    v.as_str()
                        .map(|s| expand_env(s, secrets).trim().to_owned())
                        .or_else(|| v.as_u64().map(|n| n.to_string()))
                })
                .filter(|s| !s.is_empty())
        };
        let env_opt = |name: &str| {
            std::env::var(name)
                .ok()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| secrets.get(name).filter(|s| !s.trim().is_empty()).cloned())
        };
        let parse_str_list = |keys: &[&str], env_names: &[&str]| -> Vec<String> {
            let mut out = Vec::new();
            for key in keys {
                match extra.get(*key).or_else(|| section.get(*key)) {
                    Some(serde_yaml::Value::Sequence(items)) => {
                        for item in items {
                            if let Some(s) = item.as_str() {
                                for part in expand_env(s, secrets).split(',') {
                                    let t = part.trim();
                                    if !t.is_empty() {
                                        out.push(t.to_owned());
                                    }
                                }
                            } else if let Some(n) = item.as_u64() {
                                out.push(n.to_string());
                            }
                        }
                    }
                    Some(serde_yaml::Value::String(s)) => {
                        for part in expand_env(s, secrets).split(',') {
                            let t = part.trim();
                            if !t.is_empty() {
                                out.push(t.to_owned());
                            }
                        }
                    }
                    Some(serde_yaml::Value::Number(n)) => {
                        if let Some(u) = n.as_u64() {
                            out.push(u.to_string());
                        }
                    }
                    _ => {}
                }
                if !out.is_empty() {
                    break;
                }
            }
            if out.is_empty() {
                for env_name in env_names {
                    if let Some(val) = env_opt(env_name) {
                        for part in val.split(',') {
                            let t = part.trim();
                            if !t.is_empty() {
                                out.push(t.to_owned());
                            }
                        }
                    }
                    if !out.is_empty() {
                        break;
                    }
                }
            }
            out.sort();
            out.dedup();
            out
        };

        let bot_token = str_opt("bot_token")
            .or_else(|| str_opt("token"))
            .or_else(|| env_opt("DISCORD_BOT_TOKEN"));
        let enabled_explicit = section
            .get("enabled")
            .filter(|v| !v.is_null())
            .map(|v| truthy(v, false));
        let enabled_env =
            env_opt("DISCORD_ENABLED").map(|v| truthy(&serde_yaml::Value::String(v), false));
        let enabled = enabled_explicit
            .or(enabled_env)
            .unwrap_or_else(|| bot_token.is_some());
        let allowed_users =
            parse_str_list(&["allowed_users", "allow_from"], &["DISCORD_ALLOWED_USERS"]);
        let admin_users = parse_str_list(
            &["allow_admin_from", "admin_users"],
            &["DISCORD_ADMIN_USERS", "DISCORD_ALLOW_ADMIN_FROM"],
        );
        let allow_all_users = extra
            .get("allow_all_users")
            .or_else(|| section.get("allow_all_users"))
            .filter(|v| !v.is_null())
            .map(|v| truthy(v, false))
            .or_else(|| {
                env_opt("DISCORD_ALLOW_ALL_USERS")
                    .map(|v| truthy(&serde_yaml::Value::String(v), false))
            })
            .unwrap_or(false);
        let home_channel = str_opt("home_channel").or_else(|| env_opt("DISCORD_HOME_CHANNEL"));
        let require_mention = extra
            .get("require_mention")
            .or_else(|| section.get("require_mention"))
            .filter(|v| !v.is_null())
            .map(|v| truthy(v, true))
            .or_else(|| {
                env_opt("DISCORD_REQUIRE_MENTION")
                    .map(|v| truthy(&serde_yaml::Value::String(v), true))
            })
            .unwrap_or(true);
        let free_response_channels = parse_str_list(
            &["free_response_channels"],
            &["DISCORD_FREE_RESPONSE_CHANNELS"],
        );
        let api_base_url = str_opt("api_base_url")
            .or_else(|| env_opt("DISCORD_API_BASE_URL"))
            .unwrap_or_else(|| "https://discord.com/api/v10".to_owned())
            .trim_end_matches('/')
            .to_owned();
        let gateway_url = str_opt("gateway_url").or_else(|| env_opt("DISCORD_GATEWAY_URL"));

        Self {
            enabled,
            enabled_explicit,
            bot_token,
            allowed_users,
            admin_users,
            allow_all_users,
            home_channel,
            require_mention,
            free_response_channels,
            api_base_url,
            gateway_url,
        }
    }

    pub fn is_user_allowed(&self, user_id: &str) -> bool {
        if self.allowed_users.is_empty() {
            return self.allow_all_users;
        }
        self.allowed_users.iter().any(|u| u == user_id)
    }

    pub fn is_user_admin(&self, user_id: &str) -> bool {
        if !self.is_user_allowed(user_id) {
            return false;
        }
        if self.admin_users.is_empty() {
            return !self.allow_all_users;
        }
        self.admin_users.iter().any(|u| u == user_id)
    }
}

/// `platforms.slack`: Slack Socket Mode gateway & cron delivery settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlackSettings {
    pub enabled: bool,
    pub enabled_explicit: Option<bool>,
    pub bot_token: Option<String>,
    pub app_token: Option<String>,
    pub allowed_users: Vec<String>,
    pub admin_users: Vec<String>,
    pub allow_all_users: bool,
    pub home_channel: Option<String>,
    pub require_mention: bool,
    pub free_response_channels: Vec<String>,
    pub api_base_url: String,
}

impl Default for SlackSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            enabled_explicit: None,
            bot_token: None,
            app_token: None,
            allowed_users: Vec::new(),
            admin_users: Vec::new(),
            allow_all_users: false,
            home_channel: None,
            require_mention: true,
            free_response_channels: Vec::new(),
            api_base_url: "https://slack.com/api".to_owned(),
        }
    }
}

impl SlackSettings {
    pub fn from_config(config: &serde_yaml::Value, secrets: &HashMap<String, String>) -> Self {
        let section = config
            .get("platforms")
            .and_then(|p| p.get("slack"))
            .unwrap_or(&serde_yaml::Value::Null);
        let extra = section.get("extra").unwrap_or(&serde_yaml::Value::Null);
        let str_opt = |key: &str| {
            extra
                .get(key)
                .or_else(|| section.get(key))
                .and_then(serde_yaml::Value::as_str)
                .map(|s| expand_env(s, secrets).trim().to_owned())
                .filter(|s| !s.is_empty())
        };
        let env_opt = |name: &str| {
            std::env::var(name)
                .ok()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| secrets.get(name).filter(|s| !s.trim().is_empty()).cloned())
        };
        let parse_str_list = |keys: &[&str], env_names: &[&str]| -> Vec<String> {
            let mut out = Vec::new();
            for key in keys {
                match extra.get(*key).or_else(|| section.get(*key)) {
                    Some(serde_yaml::Value::Sequence(items)) => {
                        for item in items {
                            if let Some(s) = item.as_str() {
                                for part in expand_env(s, secrets).split(',') {
                                    let t = part.trim();
                                    if !t.is_empty() {
                                        out.push(t.to_owned());
                                    }
                                }
                            }
                        }
                    }
                    Some(serde_yaml::Value::String(s)) => {
                        for part in expand_env(s, secrets).split(',') {
                            let t = part.trim();
                            if !t.is_empty() {
                                out.push(t.to_owned());
                            }
                        }
                    }
                    _ => {}
                }
                if !out.is_empty() {
                    break;
                }
            }
            if out.is_empty() {
                for env_name in env_names {
                    if let Some(val) = env_opt(env_name) {
                        for part in val.split(',') {
                            let t = part.trim();
                            if !t.is_empty() {
                                out.push(t.to_owned());
                            }
                        }
                    }
                    if !out.is_empty() {
                        break;
                    }
                }
            }
            out.sort();
            out.dedup();
            out
        };

        let bot_token = str_opt("bot_token")
            .or_else(|| str_opt("token"))
            .or_else(|| env_opt("SLACK_BOT_TOKEN"));
        let app_token = str_opt("app_token").or_else(|| env_opt("SLACK_APP_TOKEN"));
        let enabled_explicit = section
            .get("enabled")
            .filter(|v| !v.is_null())
            .map(|v| truthy(v, false));
        let enabled_env =
            env_opt("SLACK_ENABLED").map(|v| truthy(&serde_yaml::Value::String(v), false));
        let enabled = enabled_explicit
            .or(enabled_env)
            .unwrap_or_else(|| bot_token.is_some() && app_token.is_some());
        let allowed_users =
            parse_str_list(&["allowed_users", "allow_from"], &["SLACK_ALLOWED_USERS"]);
        let admin_users = parse_str_list(
            &["allow_admin_from", "admin_users"],
            &["SLACK_ADMIN_USERS", "SLACK_ALLOW_ADMIN_FROM"],
        );
        let allow_all_users = extra
            .get("allow_all_users")
            .or_else(|| section.get("allow_all_users"))
            .filter(|v| !v.is_null())
            .map(|v| truthy(v, false))
            .or_else(|| {
                env_opt("SLACK_ALLOW_ALL_USERS")
                    .map(|v| truthy(&serde_yaml::Value::String(v), false))
            })
            .unwrap_or(false);
        let home_channel = str_opt("home_channel").or_else(|| env_opt("SLACK_HOME_CHANNEL"));
        let require_mention = extra
            .get("require_mention")
            .or_else(|| section.get("require_mention"))
            .filter(|v| !v.is_null())
            .map(|v| truthy(v, true))
            .or_else(|| {
                env_opt("SLACK_REQUIRE_MENTION")
                    .map(|v| truthy(&serde_yaml::Value::String(v), true))
            })
            .unwrap_or(true);
        let free_response_channels = parse_str_list(
            &["free_response_channels"],
            &["SLACK_FREE_RESPONSE_CHANNELS"],
        );
        let api_base_url = str_opt("api_base_url")
            .or_else(|| env_opt("SLACK_API_BASE_URL"))
            .unwrap_or_else(|| "https://slack.com/api".to_owned())
            .trim_end_matches('/')
            .to_owned();

        Self {
            enabled,
            enabled_explicit,
            bot_token,
            app_token,
            allowed_users,
            admin_users,
            allow_all_users,
            home_channel,
            require_mention,
            free_response_channels,
            api_base_url,
        }
    }

    pub fn is_user_allowed(&self, user_id: &str) -> bool {
        if self.allowed_users.is_empty() {
            return self.allow_all_users;
        }
        self.allowed_users.iter().any(|u| u == user_id)
    }

    pub fn is_user_admin(&self, user_id: &str) -> bool {
        if !self.is_user_allowed(user_id) {
            return false;
        }
        if self.admin_users.is_empty() {
            return !self.allow_all_users;
        }
        self.admin_users.iter().any(|u| u == user_id)
    }
}

/// `auxiliary.<task>` as written: which model and endpoint a side task uses.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AuxiliaryRoute {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub key_env: Option<String>,
    pub api_mode: Option<String>,
    pub timeout_secs: Option<u64>,
    pub extra_body: serde_json::Map<String, serde_json::Value>,
}

impl AuxiliaryRoute {
    /// Nothing is configured: the task runs on the main route.
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    fn from_config(config: &serde_yaml::Value, task: &str) -> Self {
        Self::from_section(&config["auxiliary"][task])
    }

    fn from_section(section: &serde_yaml::Value) -> Self {
        let text = |field: &str, auto_is_unset: bool| {
            section
                .get(field)
                .and_then(serde_yaml::Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .filter(|value| !(auto_is_unset && value.eq_ignore_ascii_case("auto")))
                .map(str::to_owned)
        };
        Self {
            provider: text("provider", true),
            model: text("model", true),
            base_url: text("base_url", false),
            api_key: text("api_key", false),
            key_env: text("key_env", false).or_else(|| text("api_key_env", false)),
            api_mode: text("api_mode", false).map(|mode| canonical_api_mode(&mode)),
            timeout_secs: section
                .get("timeout")
                .and_then(serde_yaml::Value::as_f64)
                .filter(|seconds| *seconds > 0.0)
                .map(|seconds| seconds.ceil() as u64),
            extra_body: section
                .get("extra_body")
                .and_then(|body| serde_json::to_value(body).ok())
                .and_then(|body| match body {
                    serde_json::Value::Object(map) => Some(map),
                    _ => None,
                })
                .unwrap_or_default(),
        }
    }
}

pub struct FallbackSettings {
    pub model: String,
    pub provider: &'static str,
    pub responses: bool,
    pub base_url: String,
    pub api_key: Option<String>,
    pub timeout_secs: Option<u64>,
}

impl Default for ChatSettings {
    fn default() -> Self {
        Self {
            ui_mode: UiModeSetting::Auto,
            resume_display: ResumeDisplaySettings::default(),
            terminal_osc: TerminalOscSettings::default(),
            streaming: true,
            prompt_cache_ttl: PromptCacheTtl::Auto,
            model: None,
            provider: "custom",
            responses: false,
            base_url: None,
            api_key: None,
            config_api_key: None,
            redact_secrets: true,
            keep_phone_numbers: false,
            stall_guards: true,
            intent_ack_continuation: crate::stall_guards::IntentAckContinuation::default(),
            reasoning: crate::reasoning::ReasoningSettings::default(),
            prefill_file: None,
            named_custom: false,
            compression_route: AuxiliaryRoute::default(),
            vision_route: AuxiliaryRoute::default(),
            delegation_route: AuxiliaryRoute::default(),
            default_headers: Vec::new(),
            custom_providers: Vec::new(),
            misplaced_keys: Vec::new(),
            model_overrides: ModelOverrides::default(),
            model_timeout_secs: None,
            api_max_attempts: 3,
            max_turns: 90,
            fallbacks: Vec::new(),
            prompt: PromptSettings::default(),
            compression: CompactionSettings::default(),
            approval_timeout_secs: 300,
            terminal_local: true,
            terminal_env: crate::terminal::TerminalSettings::default(),
            approvals: crate::approval_policy::ApprovalSettings::default(),
            delegation: crate::delegation::DelegationSettings::default(),
            clarify_timeout_secs: 90,
            mcp_servers: Vec::new(),
            mcp_result_size_chars: crate::mcp_media::DEFAULT_MCP_RESULT_SIZE_CHARS,
            web: WebSettings::default(),
            browser: BrowserSettings::default(),
            memory: MemorySettings::default(),
            vision: crate::vision_tool::VisionSettings::default(),
            image_gen: crate::image_gen::ImageGenSettings::default(),
            tts: crate::tts_tool::TtsSettings::default(),
            stt: crate::stt::SttSettings::default(),
            x_search: crate::x_search::XSearchSettings::default(),
            tools: ToolPolicy::allow_all(),
            image_input_mode_text: false,
            api_server: ApiServerSettings::default(),
            telegram: TelegramSettings::default(),
            discord: DiscordSettings::default(),
            slack: SlackSettings::default(),
            vertex: crate::providers::vertex::VertexSettings::default(),
            bedrock: crate::providers::bedrock::BedrockSettings::default(),
            openai_api_key: None,
            openai_base_url: None,
            secrets: HashMap::new(),
            anthropic_api_key: None,
            anthropic_base_url: None,
        }
    }
}

impl ChatSettings {
    pub fn openai_key_for(&self, base_url: &str) -> Option<String> {
        scoped_key(
            "OPENAI_API_KEY",
            "OPENAI_BASE_URL",
            self.openai_api_key.as_ref(),
            self.openai_base_url.as_ref(),
            &["openai.com", "openai.azure.com"],
            base_url,
        )
    }

    pub fn anthropic_key_for(&self, base_url: &str) -> Option<String> {
        for var in [
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN",
        ] {
            if let Some(key) = scoped_key(
                var,
                "ANTHROPIC_BASE_URL",
                None,
                self.anthropic_base_url.as_ref(),
                &["anthropic.com"],
                base_url,
            ) {
                return Some(key);
            }
        }
        scoped_key(
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_BASE_URL",
            self.anthropic_api_key.as_ref(),
            self.anthropic_base_url.as_ref(),
            &["anthropic.com"],
            base_url,
        )
    }

    pub fn nvidia_key_for(&self, base_url: &str) -> Option<String> {
        let profile_key = self.secrets.get(crate::providers::nvidia::NVIDIA_KEY_ENV);
        let profile_url = self
            .secrets
            .get(crate::providers::nvidia::NVIDIA_BASE_URL_ENV);
        scoped_key(
            crate::providers::nvidia::NVIDIA_KEY_ENV,
            crate::providers::nvidia::NVIDIA_BASE_URL_ENV,
            profile_key,
            profile_url,
            &["integrate.api.nvidia.com", "nvidia.com"],
            base_url,
        )
    }

    pub fn secrets(&self) -> &HashMap<String, String> {
        &self.secrets
    }

    /// An environment variable, else a profile `.env` value; empty values count as unset.
    pub fn secret(&self, name: &str) -> Option<String> {
        std::env::var(name)
            .ok()
            .or_else(|| self.secrets.get(name).cloned())
            .filter(|value| !value.trim().is_empty())
    }

    /// The key of a named provider: only to its own host or to the endpoint override paired with it.
    fn profile_key_for(&self, profile: &profiles::Profile, base_url: &str) -> Option<String> {
        let lookup = |name: &str| {
            std::env::var(name)
                .ok()
                .or_else(|| self.secrets.get(name).cloned())
                .filter(|value| !value.trim().is_empty())
        };
        let key = profile.key_envs.iter().find_map(|name| lookup(name))?;
        let host = reqwest::Url::parse(&profile.base_url)
            .ok()?
            .host_str()?
            .to_owned();
        let target = reqwest::Url::parse(base_url).ok()?;
        let own_host = target.host_str().is_some_and(|candidate| {
            candidate == host
                || candidate
                    .strip_suffix(host.as_str())
                    .is_some_and(|prefix| prefix.ends_with('.'))
        });
        let paired = profile
            .base_url_envs
            .iter()
            .find_map(|name| lookup(name))
            .is_some_and(|value| {
                value.trim().trim_end_matches('/') == base_url.trim().trim_end_matches('/')
            });
        (own_host || paired).then_some(key)
    }

    /// The vendor key allowed for `base_url`, chosen by provider name.
    /// Custom endpoints and named providers may run without a key (local servers): the reference
    /// sends the placeholder `no-key-required` there. Vendor providers need a real one.
    pub fn keyless_endpoint(provider: &str) -> bool {
        !matches!(
            provider,
            "openai" | "anthropic" | "nvidia" | "bedrock" | "vertex"
        ) && crate::providers::oauth::resolve_oauth_provider(provider).is_none()
            && profiles::lookup(provider).is_none()
    }

    pub fn vendor_key_for(&self, provider: &str, base_url: &str) -> Option<String> {
        match provider {
            "openai" => self.openai_key_for(base_url),
            "anthropic" => self.anthropic_key_for(base_url),
            "nvidia" => self.nvidia_key_for(base_url),
            other => match profiles::lookup(other) {
                Some(profile) => self.profile_key_for(profile, base_url),
                // Custom endpoints keep using an OpenAI key paired with their URL.
                None => self.openai_key_for(base_url),
            },
        }
    }
}

/// A vendor key is sent only to the vendor's own hosts or to the URL it was paired with.
fn scoped_key(
    key_var: &str,
    url_var: &str,
    profile_key: Option<&String>,
    profile_url: Option<&String>,
    domains: &[&str],
    base_url: &str,
) -> Option<String> {
    let key = std::env::var(key_var)
        .ok()
        .or_else(|| profile_key.cloned())?;
    let paired = std::env::var(url_var).ok().or_else(|| profile_url.cloned());
    let url = reqwest::Url::parse(base_url).ok()?;
    let host = url.host_str()?;
    let allowed_host = domains.iter().any(|domain| {
        host == *domain
            || host
                .strip_suffix(domain)
                .is_some_and(|prefix| prefix.ends_with('.'))
    });
    let paired = paired.is_some_and(|value| {
        value.trim().trim_end_matches('/') == base_url.trim().trim_end_matches('/')
    });
    (allowed_host || paired).then_some(key)
}

pub fn profile_home(profile: Option<&str>) -> Result<Option<PathBuf>, String> {
    let configured_home = std::env::var_os("HSR_HOME")
        .filter(|value| !value.is_empty())
        .or_else(|| std::env::var_os("HERMES_HOME").filter(|value| !value.is_empty()))
        .map(PathBuf::from);
    #[cfg(windows)]
    let default_home = std::env::home_dir;
    #[cfg(not(windows))]
    let default_home = || std::env::var_os("HOME").map(PathBuf::from);
    let home = configured_home.or_else(|| default_home().map(|home| home.join(".hsr")));
    let Some(home) = home else {
        return if profile.is_some() {
            Err("profile root is unavailable".into())
        } else {
            Ok(None)
        };
    };
    let is_named_home = home
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|parent| parent == "profiles");
    let root = if is_named_home {
        home.parent()
            .and_then(Path::parent)
            .unwrap_or(&home)
            .to_path_buf()
    } else {
        home.clone()
    };
    let sticky = if profile.is_none() && !is_named_home {
        match std::fs::read_to_string(root.join("active_profile")) {
            Ok(value) => Some(value.trim().trim_start_matches('\u{feff}').to_owned()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(format!("cannot read active profile: {error}")),
        }
    } else {
        None
    };
    let name = profile
        .or(sticky.as_deref())
        .filter(|name| !name.is_empty());
    let Some(name) = name else {
        return Ok(Some(home));
    };
    if name == "default" {
        return Ok(Some(root));
    }
    let valid = name.len() <= 64
        && name.bytes().enumerate().all(|(index, byte)| {
            byte.is_ascii_lowercase()
                || byte.is_ascii_digit()
                || (index > 0 && matches!(byte, b'_' | b'-'))
        });
    if !valid {
        return Err("invalid profile name".into());
    }
    let profile_home = root.join("profiles").join(name);
    let identity = ["config.yaml", ".env", "state.db"]
        .iter()
        .any(|name| profile_home.join(name).is_file());
    if !profile_home.is_dir()
        || !identity
        || root.join("profiles").join(".deleted").join(name).exists()
    {
        return Err(format!("profile '{name}' does not exist"));
    }
    Ok(Some(profile_home))
}

pub(crate) fn read_config(path: &Path) -> Result<serde_yaml::Value, String> {
    let config: serde_yaml::Value = match std::fs::read_to_string(path) {
        Ok(contents) => {
            serde_yaml::from_str(&contents).map_err(|_| "invalid profile config.yaml")?
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => serde_yaml::Value::Null,
        Err(error) => return Err(format!("cannot read profile config: {error}")),
    };
    if !config.is_mapping() && !config.is_null() {
        return Err("profile config.yaml must be a mapping".into());
    }
    let mut config = config;
    if let Some(Ok(entries)) = path
        .parent()
        .map(|home| home.join(".env"))
        .filter(|env| env.exists())
        .map(|env| {
            dotenvy::from_path_iter(env).map(|iter| iter.flatten().collect::<HashMap<_, _>>())
        })
    {
        expand_config(&mut config, &entries);
    } else {
        expand_config(&mut config, &HashMap::new());
    }
    Ok(config)
}

pub fn load_chat_settings(home: Option<&Path>) -> Result<ChatSettings, String> {
    let terminal_env = std::env::var_os("TERMINAL_ENV");
    let Some(home) = home else {
        let ui_mode = UiModeSetting::from_config(&serde_yaml::Value::Null, &HashMap::new());
        return Ok(ChatSettings {
            ui_mode,
            model_timeout_secs: env_model_timeout_secs(&HashMap::new()),
            terminal_local: terminal_env
                .as_deref()
                .is_none_or(|backend| backend == "local"),
            ..ChatSettings::default()
        });
    };
    let config = read_config(&home.join("config.yaml"))?;
    let mut settings = ChatSettings {
        prompt: PromptSettings::from_config(&config),
        compression: CompactionSettings::from_config(&config),
        approval_timeout_secs: config["approvals"]["timeout"]
            .as_u64()
            .and_then(|value| u32::try_from(value).ok())
            .filter(|value| *value > 0)
            .unwrap_or(300),
        ..ChatSettings::default()
    };
    settings.keep_phone_numbers = keeps_phone_numbers(&config);
    settings.resume_display = ResumeDisplaySettings::from_config(&config);
    settings.terminal_osc = TerminalOscSettings::from_config(&config);
    settings.stall_guards = crate::stall_guards::parse_stall_guards(&config);
    settings.intent_ack_continuation =
        crate::stall_guards::IntentAckContinuation::from_config(&config);
    settings.reasoning = crate::reasoning::ReasoningSettings::from_config(&config);
    settings.custom_providers = custom_providers(&config);
    settings.misplaced_keys = misplaced_endpoint_keys(&config);
    settings.model_overrides = ModelOverrides::from_config(&config);
    let mut named_key_env = None;
    if let Some(model) = config.get("model") {
        if let Some(name) = model.as_str() {
            settings.model = Some(name.to_owned());
        } else if model.is_mapping() {
            let name = model.get("provider").and_then(serde_yaml::Value::as_str);
            let name = name.unwrap_or("");
            let resolved = resolve_provider(name).map(|found| (found, None));
            let Some(((provider, profile_responses), named)) = resolved.or_else(|| {
                // A key or name from `providers:`: the endpoint is the entry's.
                named_provider(&settings.custom_providers, name)
                    .map(|entry| (("custom", false), Some(entry.clone())))
            }) else {
                return Err(format!("provider '{name}' is not supported"));
            };
            if let Some(entry) = named.as_ref().filter(|entry| !entry.enabled) {
                return Err(format!(
                    "provider '{}' is disabled in config (providers.{}.enabled: false)",
                    name, entry.key
                ));
            }
            settings.provider = provider;
            settings.named_custom = named.is_some();
            settings.default_headers = model
                .get("default_headers")
                .and_then(serde_yaml::Value::as_mapping)
                .map(|headers| {
                    headers
                        .iter()
                        .filter_map(|(name, value)| Some((scalar_text(name)?, scalar_text(value)?)))
                        .collect()
                })
                .unwrap_or_default();
            let configured_mode = named
                .as_ref()
                .and_then(|entry| entry.api_mode.as_deref())
                .or_else(|| model.get("api_mode").and_then(serde_yaml::Value::as_str));
            settings.responses = provider != "anthropic"
                && match configured_mode {
                    Some("codex_responses") => true,
                    Some("chat_completions") => false,
                    _ => profile_responses,
                };
            if configured_mode == Some("anthropic_messages") && named.is_some() {
                settings.provider = "anthropic";
            }
            let text = |field: &str| {
                model
                    .get(field)
                    .and_then(serde_yaml::Value::as_str)
                    .map(str::to_owned)
            };
            settings.model = text("default")
                .or_else(|| named.as_ref().map(|entry| entry.model.clone()))
                .filter(|model| !model.is_empty());
            // The entry's endpoint and key win over `model.base_url` and `model.api_key`.
            settings.config_api_key = named
                .as_ref()
                .and_then(|entry| entry.api_key.clone())
                .or_else(|| text("api_key"))
                .map(|key| key.trim().to_owned())
                .filter(|key| !key.is_empty());
            named_key_env = named.as_ref().and_then(|entry| entry.key_env.clone());
            settings.base_url = named
                .as_ref()
                .map(|entry| entry.base_url.clone())
                .or_else(|| text("base_url"));
            if settings.base_url.as_deref().is_none_or(str::is_empty) {
                settings.base_url = default_base_url(provider).map(str::to_owned);
            }
            settings.model_timeout_secs = model
                .get("timeout")
                .or_else(|| model.get("timeout_secs"))
                .and_then(parse_timeout_secs)
                .or_else(|| named.as_ref().and_then(|entry| entry.timeout_secs));
        } else if !model.is_null() {
            return Err("invalid model settings in config.yaml".into());
        }
    }
    let agent = config.get("agent");
    if let Some(attempts) = agent
        .and_then(|agent| agent.get("api_max_retries"))
        .and_then(serde_yaml::Value::as_i64)
        .and_then(|value| u32::try_from(value.max(1)).ok())
    {
        settings.api_max_attempts = attempts;
    }
    if let Some(max_turns) = agent
        .and_then(|agent| agent.get("max_turns"))
        .filter(|value| !value.is_null())
        .or_else(|| config.get("max_turns"))
        .and_then(serde_yaml::Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
        .filter(|value| *value > 0)
    {
        settings.max_turns = max_turns;
    }
    let mut secrets = HashMap::new();
    let env_path = home.join(".env");
    if env_path.exists() {
        let iter = dotenvy::from_path_iter(&env_path).map_err(|_| "cannot read profile .env")?;
        for entry in iter {
            let (key, value) = entry.map_err(|_| "invalid profile .env")?;
            secrets.insert(key, value);
        }
    }
    settings.secrets = secrets.clone();
    if settings.model_timeout_secs.is_none() {
        settings.model_timeout_secs = config
            .get("timeouts")
            .and_then(|t| {
                t.get("model")
                    .or_else(|| t.get("api"))
                    .or_else(|| t.get("provider"))
            })
            .and_then(parse_timeout_secs)
            .or_else(|| env_model_timeout_secs(&secrets));
    }
    settings.ui_mode = UiModeSetting::from_config(&config, &secrets);
    settings.prompt_cache_ttl = PromptCacheTtl::from_config(&config);
    settings.streaming = config
        .get("display")
        .and_then(|d| d.get("streaming"))
        .filter(|v| !v.is_null())
        .or_else(|| {
            config
                .get("streaming")
                .and_then(|s| s.get("enabled"))
                .filter(|v| !v.is_null())
        })
        .is_none_or(|v| truthy(v, true));
    let ephemeral_env = std::env::var("HERMES_EPHEMERAL_SYSTEM_PROMPT")
        .ok()
        .or_else(|| secrets.get("HERMES_EPHEMERAL_SYSTEM_PROMPT").cloned());
    settings.prompt = PromptSettings::from_config_with_env(&config, ephemeral_env.as_deref());
    let policy = std::env::var("HERMES_REDACT_SECRETS")
        .ok()
        .or_else(|| secrets.get("HERMES_REDACT_SECRETS").cloned())
        .or_else(|| match &config["security"]["redact_secrets"] {
            serde_yaml::Value::Null => None,
            serde_yaml::Value::Bool(flag) => Some(flag.to_string()),
            serde_yaml::Value::String(text) => Some(text.clone()),
            serde_yaml::Value::Number(number) => Some(number.to_string()),
            _ => Some(String::new()),
        });
    if let Some(raw) = policy {
        settings.redact_secrets = matches!(
            raw.trim().to_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        );
    }
    settings.vertex = crate::providers::vertex::VertexSettings::from_config(&config);
    settings.bedrock = crate::providers::bedrock::BedrockSettings::from_config(&config);
    // A named provider's endpoint may be overridden from the environment or the profile `.env`.
    let configured_base_url = config["model"]
        .get("base_url")
        .and_then(serde_yaml::Value::as_str)
        .is_some_and(|url| !url.is_empty());
    if !configured_base_url {
        if settings.provider == "nvidia" {
            let overridden = std::env::var(crate::providers::nvidia::NVIDIA_BASE_URL_ENV)
                .ok()
                .or_else(|| {
                    secrets
                        .get(crate::providers::nvidia::NVIDIA_BASE_URL_ENV)
                        .cloned()
                })
                .filter(|value| !value.trim().is_empty());
            if overridden.is_some() {
                settings.base_url = overridden;
            }
        } else if settings.provider == "bedrock" {
            let overridden = std::env::var("BEDROCK_BASE_URL")
                .ok()
                .or_else(|| secrets.get("BEDROCK_BASE_URL").cloned())
                .filter(|value| !value.trim().is_empty());
            if overridden.is_some() {
                settings.base_url = overridden;
            } else {
                let region =
                    crate::providers::bedrock::resolve_bedrock_region(&settings.bedrock, &secrets);
                settings.base_url =
                    Some(crate::providers::bedrock::bedrock_runtime_base_url(&region));
            }
        } else if let Some(profile) = profiles::lookup(settings.provider) {
            let overridden = profile.base_url_envs.iter().find_map(|name| {
                std::env::var(name)
                    .ok()
                    .or_else(|| secrets.get(name).cloned())
                    .filter(|value| !value.trim().is_empty())
            });
            if overridden.is_some() {
                settings.base_url = overridden;
            }
        }
    }
    if settings.config_api_key.is_none() {
        settings.config_api_key = named_key_env
            .and_then(|name| {
                std::env::var(&name)
                    .ok()
                    .or_else(|| secrets.get(&name).cloned())
            })
            .filter(|key| !key.trim().is_empty());
    }
    settings.api_key = secrets.get("HERMES_API_KEY").cloned();
    settings.openai_api_key = secrets.get("OPENAI_API_KEY").cloned();
    settings.openai_base_url = secrets.get("OPENAI_BASE_URL").cloned();
    settings.anthropic_api_key = secrets
        .get("ANTHROPIC_API_KEY")
        .or_else(|| secrets.get("ANTHROPIC_TOKEN"))
        .or_else(|| secrets.get("CLAUDE_CODE_OAUTH_TOKEN"))
        .cloned();
    settings.anthropic_base_url = secrets.get("ANTHROPIC_BASE_URL").cloned();
    settings.prefill_file = [
        std::env::var("HERMES_PREFILL_MESSAGES_FILE").unwrap_or_default(),
        config["prefill_messages_file"]
            .as_str()
            .unwrap_or("")
            .to_owned(),
        config["agent"]["prefill_messages_file"]
            .as_str()
            .unwrap_or("")
            .to_owned(),
    ]
    .into_iter()
    .map(|path| path.trim().to_owned())
    .find(|path| !path.is_empty());
    settings.compression_route = AuxiliaryRoute::from_config(&config, "compression");
    settings.vision_route = AuxiliaryRoute::from_config(&config, "vision");
    settings.delegation_route = AuxiliaryRoute {
        // A subagent route has no timeout or body fields of its own.
        timeout_secs: None,
        extra_body: serde_json::Map::new(),
        key_env: None,
        ..AuxiliaryRoute::from_section(&config["delegation"])
    };
    settings.mcp_servers = mcp_servers(&config, &secrets, Some(home));
    settings.mcp_result_size_chars = crate::mcp_media::parse_mcp_result_size_chars(&config);
    settings.web = WebSettings::from_config(&config, &secrets, Some(home));
    settings.browser = BrowserSettings::from_config(&config, &secrets);
    settings.memory = MemorySettings::from_config(&config);
    settings.vision = crate::vision_tool::VisionSettings::from_config(
        &config,
        settings.web.website_policy.clone(),
        settings.web.allow_private_urls,
    );
    settings.image_gen = crate::image_gen::ImageGenSettings::from_config(
        &config,
        &secrets,
        settings.web.allow_private_urls,
    );
    settings.tts = crate::tts_tool::TtsSettings::from_config(&config, &secrets);
    settings.stt = crate::stt::SttSettings::from_config(&config, &secrets);
    settings.x_search =
        crate::x_search::XSearchSettings::from_config(&config, &secrets, Some(home));
    settings.tools = ToolPolicy::from_config(&config);
    settings.image_input_mode_text = config
        .get("agent")
        .and_then(|agent| agent.get("image_input_mode"))
        .and_then(serde_yaml::Value::as_str)
        .is_some_and(|mode| mode.trim().eq_ignore_ascii_case("text"));
    settings.api_server = ApiServerSettings::from_config(&config, &secrets);
    settings.telegram = TelegramSettings::from_config(&config, &secrets);
    settings.discord = DiscordSettings::from_config(&config, &secrets);
    settings.slack = SlackSettings::from_config(&config, &secrets);
    settings.clarify_timeout_secs = clarify_timeout(&config);
    settings.prompt.memory_tool = settings.tools.allows("memory");
    settings.terminal_env = crate::terminal::TerminalSettings::from_config(&config);
    if let Some(engine) = secrets
        .get("HERMES_PYTHON_ENGINE")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    {
        settings.terminal_env.python_engine = Some(engine.to_owned());
    }
    settings.approvals =
        crate::approval_policy::ApprovalSettings::from_config(&config).with_profile_dir(home);
    settings.delegation = crate::delegation::DelegationSettings::from_config(&config, &secrets);
    settings.terminal_local = match &config["terminal"]["backend"] {
        serde_yaml::Value::Null => terminal_env.as_deref().map_or_else(
            || {
                secrets
                    .get("TERMINAL_ENV")
                    .is_none_or(|backend| backend == "local")
            },
            |backend| backend == "local",
        ),
        backend => backend.as_str() == Some("local"),
    };
    let fallback = config
        .get("fallback_providers")
        .filter(|entries| !entries.is_null())
        .or_else(|| config.get("fallback_model"));
    let entries = match fallback {
        Some(serde_yaml::Value::Sequence(entries)) => entries.as_slice(),
        Some(entry @ serde_yaml::Value::Mapping(_)) => std::slice::from_ref(entry),
        _ => &[],
    };
    settings.fallbacks = entries
        .iter()
        .filter_map(|entry| fallback_settings(entry, &settings, &secrets))
        .collect();
    Ok(settings)
}

fn fallback_settings(
    entry: &serde_yaml::Value,
    settings: &ChatSettings,
    secrets: &HashMap<String, String>,
) -> Option<FallbackSettings> {
    let field = |name| {
        entry
            .get(name)
            .and_then(serde_yaml::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    let (provider, profile_responses) = resolve_provider(field("provider")?)?;
    // An empty name would mean `custom` in the primary model; a fallback must name its provider.
    let responses = match (provider, field("api_mode")) {
        ("anthropic", None | Some("anthropic_messages")) => false,
        ("anthropic", _) => return None,
        (_, None) => profile_responses,
        (_, Some("chat_completions")) => false,
        (_, Some("codex_responses")) => true,
        _ => return None,
    };
    let model = field("model")?;
    let base_url = field("base_url").or(default_base_url(provider))?;
    let api_key = if let Some(key) = field("api_key") {
        Some(key.to_owned())
    } else if let Some(name) = field("key_env") {
        Some(
            std::env::var(name)
                .ok()
                .or_else(|| secrets.get(name).cloned())
                .filter(|key| !key.trim().is_empty())?,
        )
    } else if provider != "custom" {
        Some(
            settings
                .vendor_key_for(provider, base_url)
                .filter(|key| !key.trim().is_empty())?,
        )
    } else {
        None
    };
    Some(FallbackSettings {
        model: model.to_owned(),
        provider,
        responses,
        base_url: base_url.to_owned(),
        api_key,
        timeout_secs: entry
            .get("timeout")
            .or_else(|| entry.get("timeout_secs"))
            .and_then(parse_timeout_secs),
    })
}

pub fn default_base_url(provider: &str) -> Option<&'static str> {
    match provider {
        "openai" => Some("https://api.openai.com/v1"),
        "anthropic" => Some("https://api.anthropic.com/v1"),
        "nvidia" => Some(crate::providers::nvidia::NVIDIA_BASE_URL),
        "bedrock" => Some("https://bedrock-runtime.us-east-1.amazonaws.com"),
        other => crate::providers::oauth::default_oauth_base_url(other)
            .or_else(|| profiles::lookup(other).map(|profile| profile.base_url.as_str())),
    }
}

/// The canonical provider name and whether it speaks the Responses API by default.
pub fn resolve_provider(name: &str) -> Option<(&'static str, bool)> {
    let trimmed = name.trim();
    match trimmed {
        "" | "auto" | "custom" => Some(("custom", false)),
        "openai" => Some(("openai", false)),
        "anthropic" => Some(("anthropic", false)),
        other if crate::providers::nvidia::is_nvidia_provider(other) => Some(("nvidia", false)),
        other => {
            let norm = other.to_ascii_lowercase().replace('_', "-");
            if matches!(
                norm.as_str(),
                "bedrock" | "aws" | "aws-bedrock" | "amazon-bedrock" | "amazon"
            ) {
                return Some(("bedrock", false));
            }
            if matches!(norm.as_str(), "vertex" | "vertex-ai" | "google-vertex") {
                return Some(("vertex", false));
            }
            crate::providers::oauth::resolve_oauth_provider(other).or_else(|| {
                profiles::lookup(other)
                    .map(|profile| (profile.name.as_str(), profile.uses_responses()))
            })
        }
    }
}

/// `timeouts.mcp.tool_call`, else 300 (`_resolve_tool_timeout` and `resolve_timeout`): a number or a
/// numeric string, not a boolean; zero, a negative number and anything else invalid fall through to
/// the default; the longest value is one year.
fn mcp_tool_call_timeout(config: &serde_yaml::Value) -> f64 {
    let raw = config
        .get("timeouts")
        .and_then(|timeouts| timeouts.get("mcp"))
        .and_then(|mcp| mcp.get("tool_call"));
    let value = match raw {
        Some(serde_yaml::Value::Number(number)) => number.as_f64(),
        Some(serde_yaml::Value::String(text)) => text.trim().parse::<f64>().ok(),
        _ => None,
    };
    value
        .filter(|value| !value.is_nan() && *value > 0.0)
        .map_or(crate::mcp::DEFAULT_TOOL_TIMEOUT_SECS, |value| {
            value.min(crate::mcp::MAX_TIMEOUT_SECS)
        })
}

/// Servers from `mcp_servers`: stdio (`command`) or Streamable HTTP (`url`).
fn mcp_servers(
    config: &serde_yaml::Value,
    secrets: &HashMap<String, String>,
    home: Option<&Path>,
) -> Vec<McpServerConfig> {
    let Some(entries) = config
        .get("mcp_servers")
        .and_then(serde_yaml::Value::as_mapping)
    else {
        return Vec::new();
    };
    let expand = |text: &str| expand_env(text, secrets);
    let default_tool_timeout = mcp_tool_call_timeout(config);
    entries
        .iter()
        .filter_map(|(name, entry)| {
            let name = name.as_str()?.to_owned();
            if !truthy(
                entry.get("enabled").unwrap_or(&serde_yaml::Value::Null),
                true,
            ) {
                return None;
            }
            let url = entry
                .get("url")
                .and_then(serde_yaml::Value::as_str)
                .map(&expand)
                .filter(|url| !url.is_empty());
            let command = match (
                &url,
                entry.get("command").and_then(serde_yaml::Value::as_str),
            ) {
                (_, Some(command)) => expand(command),
                (Some(_), None) => String::new(),
                (None, None) => return None,
            };
            let mut headers: std::collections::BTreeMap<String, String> = entry
                .get("headers")
                .and_then(serde_yaml::Value::as_mapping)
                .map(|headers| {
                    headers
                        .iter()
                        .filter_map(|(key, value)| {
                            Some((key.as_str()?.to_owned(), expand(value.as_str()?)))
                        })
                        .collect()
                })
                .unwrap_or_default();
            if url.is_some()
                && !headers
                    .keys()
                    .any(|k| k.eq_ignore_ascii_case("authorization"))
            {
                if let Some(token) =
                    home.and_then(|h| crate::providers::oauth::resolve_mcp_oauth_token(h, &name))
                {
                    headers.insert("Authorization".to_owned(), format!("Bearer {token}"));
                }
            }
            let args = entry
                .get("args")
                .and_then(serde_yaml::Value::as_sequence)
                .map(|args| {
                    args.iter()
                        .filter_map(serde_yaml::Value::as_str)
                        .map(&expand)
                        .collect()
                })
                .unwrap_or_default();
            let env = entry
                .get("env")
                .and_then(serde_yaml::Value::as_mapping)
                .map(|env| {
                    env.iter()
                        .filter_map(|(key, value)| {
                            let value = match value {
                                serde_yaml::Value::String(text) => expand(text),
                                serde_yaml::Value::Number(number) => number.to_string(),
                                serde_yaml::Value::Bool(flag) => flag.to_string(),
                                _ => return None,
                            };
                            Some((key.as_str()?.to_owned(), value))
                        })
                        .collect()
                })
                .unwrap_or_default();
            let tool_timeout = entry
                .get("timeout")
                .and_then(serde_yaml::Value::as_f64)
                .filter(|value| value.is_finite() && *value > 0.0)
                .map_or(default_tool_timeout, |value| {
                    value.min(crate::mcp::MAX_TIMEOUT_SECS)
                });
            let seconds = |key, default| {
                entry
                    .get(key)
                    .and_then(serde_yaml::Value::as_u64)
                    .filter(|value| *value > 0)
                    .unwrap_or(default)
            };
            let transport = entry
                .get("transport")
                .and_then(serde_yaml::Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty());
            let (approval, untrusted) =
                parse_mcp_approval(&name, entry.get("trust"), entry.get("approval"));
            Some(McpServerConfig {
                name,
                command,
                args,
                env,
                url,
                headers,
                transport,
                timeout_secs: tool_timeout,
                connect_timeout_secs: seconds("connect_timeout", 60),
                // `tools.resources: false` hides the resource tools of a server that offers them.
                resources: truthy(
                    entry
                        .get("tools")
                        .and_then(|tools| tools.get("resources"))
                        .unwrap_or(&serde_yaml::Value::Null),
                    true,
                ),
                // `tools.prompts: false` hides the prompt tools of a server that offers them.
                prompts: truthy(
                    entry
                        .get("tools")
                        .and_then(|tools| tools.get("prompts"))
                        .unwrap_or(&serde_yaml::Value::Null),
                    true,
                ),
                include: entry
                    .get("tools")
                    .and_then(|tools| tools.get("include"))
                    .and_then(serde_yaml::Value::as_sequence)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(serde_yaml::Value::as_str)
                            .map(|s| s.trim().to_owned())
                            .filter(|s| !s.is_empty())
                            .collect()
                    }),
                exclude: entry
                    .get("tools")
                    .and_then(|tools| tools.get("exclude"))
                    .and_then(serde_yaml::Value::as_sequence)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(serde_yaml::Value::as_str)
                            .map(|s| s.trim().to_owned())
                            .filter(|s| !s.is_empty())
                            .collect()
                    })
                    .unwrap_or_default(),
                defer: truthy(
                    entry
                        .get("defer")
                        .or_else(|| entry.get("tools").and_then(|t| t.get("defer")))
                        .unwrap_or(&serde_yaml::Value::Null),
                    false,
                ),
                sampling: parse_mcp_sampling(entry.get("sampling")),
                elicitation: parse_mcp_toggle_or_map(entry.get("elicitation")),
                approval,
                untrusted,
            })
        })
        .collect()
}

/// Parse `mcp_servers.<name>.elicitation`: accepts a bool/string or a mapping `{enabled: bool}`
/// (matching the reference dict shape; missing `enabled` inside a mapping defaults to `true`,
/// while an absent key defaults to `false`).
fn parse_mcp_toggle_or_map(raw: Option<&serde_yaml::Value>) -> bool {
    match raw {
        None | Some(serde_yaml::Value::Null) => false,
        Some(serde_yaml::Value::Mapping(map)) => truthy(
            map.get(serde_yaml::Value::String("enabled".into()))
                .unwrap_or(&serde_yaml::Value::Null),
            true,
        ),
        Some(other) => truthy(other, false),
    }
}

/// Parse `mcp_servers.<name>.sampling`: accepts a bool/string or the reference mapping
/// `{enabled, max_rpm, timeout, max_tokens_cap, model, allowed_models}`.
fn parse_mcp_sampling(raw: Option<&serde_yaml::Value>) -> crate::mcp::McpSamplingConfig {
    let mut cfg = crate::mcp::McpSamplingConfig::default();
    match raw {
        None | Some(serde_yaml::Value::Null) => {}
        Some(serde_yaml::Value::Mapping(map)) => {
            let get = |k: &str| map.get(serde_yaml::Value::String(k.into()));
            cfg.enabled = truthy(get("enabled").unwrap_or(&serde_yaml::Value::Null), true);
            cfg.max_rpm = get("max_rpm")
                .and_then(serde_yaml::Value::as_u64)
                .filter(|v| *v > 0)
                .and_then(|v| u32::try_from(v).ok());
            cfg.timeout_secs = get("timeout")
                .and_then(serde_yaml::Value::as_u64)
                .filter(|v| *v > 0);
            cfg.max_tokens_cap = get("max_tokens_cap")
                .and_then(serde_yaml::Value::as_u64)
                .filter(|v| *v > 0)
                .map(|v| v.min(crate::mcp::MAX_SAMPLING_TOKENS));
            cfg.model = get("model")
                .and_then(serde_yaml::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            cfg.allowed_models = get("allowed_models")
                .and_then(serde_yaml::Value::as_sequence)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(serde_yaml::Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
        }
        Some(other) => {
            cfg.enabled = truthy(other, false);
        }
    }
    cfg
}

/// Parse `mcp_servers.<name>.trust` (reference: `full | untrusted`, fail-closed) and
/// `mcp_servers.<name>.approval` (`off | writes | ask | bool`, fail-closed). When both are set,
/// the stricter gate wins. Returns `(approval_mode, untrusted)`.
fn parse_mcp_approval(
    server_name: &str,
    trust: Option<&serde_yaml::Value>,
    approval: Option<&serde_yaml::Value>,
) -> (crate::mcp::McpApprovalMode, bool) {
    use crate::mcp::McpApprovalMode;

    let (trust_mode, untrusted) = match trust {
        None | Some(serde_yaml::Value::Null) => (McpApprovalMode::Off, false),
        Some(serde_yaml::Value::String(raw)) => match McpApprovalMode::parse_trust(raw) {
            Ok(mode) => (mode, mode != McpApprovalMode::Off),
            Err(fallback) => {
                eprintln!(
                    "Warning: unrecognized mcp_servers.{server_name}.trust value {raw:?}; defaulting to untrusted (all-tool approval)"
                );
                (fallback, true)
            }
        },
        Some(other) => {
            eprintln!(
                "Warning: invalid mcp_servers.{server_name}.trust value {other:?}; defaulting to untrusted (all-tool approval)"
            );
            (McpApprovalMode::Ask, true)
        }
    };

    let approval_mode = match approval {
        None | Some(serde_yaml::Value::Null) => McpApprovalMode::Off,
        Some(serde_yaml::Value::Bool(false)) => McpApprovalMode::Off,
        Some(serde_yaml::Value::Bool(true)) => McpApprovalMode::Ask,
        Some(serde_yaml::Value::String(raw)) => match McpApprovalMode::parse_strict(raw) {
            Ok(mode) => mode,
            Err(fallback) => {
                eprintln!(
                    "Warning: unrecognized mcp_servers.{server_name}.approval value {raw:?}; failing closed to writes approval"
                );
                fallback
            }
        },
        Some(other) => {
            eprintln!(
                "Warning: invalid mcp_servers.{server_name}.approval value {other:?}; failing closed to writes approval"
            );
            McpApprovalMode::Writes
        }
    };

    (trust_mode.max(approval_mode), untrusted)
}

/// Replace `${NAME}` and `${env:NAME}` from the profile `.env` or the process environment.
/// Unknown names, other secret sources (`${vault:X}`) and an empty name stay as written, so a
/// missing secret is visible in the failure.
pub(crate) fn expand_env(text: &str, secrets: &HashMap<String, String>) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let inner = after[..end].trim();
        let name = match inner.strip_prefix("env:") {
            Some(name) => name.trim(),
            None if is_other_source(inner) => "",
            None => inner,
        };
        let value = (!name.is_empty())
            .then(|| {
                secrets
                    .get(name)
                    .cloned()
                    .or_else(|| std::env::var(name).ok())
            })
            .flatten();
        match value {
            Some(value) => out.push_str(&value),
            None => out.push_str(&rest[start..start + 3 + end]),
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

/// `bitwarden:FOO`, `vault:path`: a source other than the environment.
fn is_other_source(reference: &str) -> bool {
    reference.split_once(':').is_some_and(|(source, _)| {
        source.starts_with(|c: char| c.is_ascii_lowercase())
            && source
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
    })
}

/// Expand references in every string value of the config; keys are left alone.
fn expand_config(value: &mut serde_yaml::Value, secrets: &HashMap<String, String>) {
    match value {
        serde_yaml::Value::String(text) if text.contains("${") => {
            *text = expand_env(text, secrets);
        }
        serde_yaml::Value::Sequence(items) => {
            items
                .iter_mut()
                .for_each(|item| expand_config(item, secrets));
        }
        serde_yaml::Value::Mapping(map) => {
            map.iter_mut()
                .for_each(|(_, item)| expand_config(item, secrets));
        }
        serde_yaml::Value::Tagged(tagged) => expand_config(&mut tagged.value, secrets),
        _ => {}
    }
}

/// The tool policy of a platform for the profile at `home` (all tools without a profile).
pub fn load_tool_policy(home: Option<&Path>, platform: &str) -> Result<ToolPolicy, String> {
    let Some(home) = home else {
        return Ok(ToolPolicy::allow_all());
    };
    Ok(ToolPolicy::for_platform(
        &read_config(&home.join("config.yaml"))?,
        platform,
    ))
}

/// Seconds the CLI waits for an answer to a question; 0 means no limit.
fn clarify_timeout(config: &serde_yaml::Value) -> u32 {
    let raw = config
        .get("clarify")
        .and_then(|clarify| clarify.get("timeout"))
        .filter(|value| !value.is_null())
        .or_else(|| {
            config
                .get("agent")
                .and_then(|agent| agent.get("clarify_timeout"))
        });
    let seconds = match raw {
        None => 90,
        Some(value) => value
            .as_i64()
            .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
            .unwrap_or(90),
    };
    u32::try_from(seconds.max(0)).unwrap_or(90)
}

/// Summary of an `mcp_servers.<name>` entry in `config.yaml` (including disabled entries).
#[derive(Clone, Debug, serde::Serialize)]
pub struct McpServerSummary {
    pub name: String,
    pub enabled: bool,
    pub transport: String,
    pub target: String,
    pub trust: String,
    pub defer: bool,
}

/// Read raw `config.yaml` and list all configured `mcp_servers` entries (both enabled and disabled).
pub fn list_configured_mcp_servers(home: Option<&Path>) -> Result<Vec<McpServerSummary>, String> {
    let Some(home) = home else {
        return Ok(Vec::new());
    };
    let path = home.join("config.yaml");
    if !path.exists() {
        return Ok(Vec::new());
    }
    let raw = std::fs::read_to_string(&path)
        .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    let doc: serde_yaml::Value = serde_yaml::from_str(&raw)
        .map_err(|e| format!("failed to parse {}: {e}", path.display()))?;
    let Some(map) = doc
        .get("mcp_servers")
        .and_then(serde_yaml::Value::as_mapping)
    else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for (k, v) in map {
        let Some(name) = k.as_str() else {
            continue;
        };
        let enabled = v
            .get("enabled")
            .and_then(serde_yaml::Value::as_bool)
            .unwrap_or(true);
        let (transport, target) =
            if let Some(url) = v.get("url").and_then(serde_yaml::Value::as_str) {
                ("http".to_owned(), url.to_owned())
            } else if let Some(cmd) = v.get("command").and_then(serde_yaml::Value::as_str) {
                let args = v
                    .get("args")
                    .and_then(serde_yaml::Value::as_sequence)
                    .map(|seq| {
                        seq.iter()
                            .filter_map(serde_yaml::Value::as_str)
                            .collect::<Vec<_>>()
                            .join(" ")
                    })
                    .unwrap_or_default();
                let full = if args.is_empty() {
                    cmd.to_owned()
                } else {
                    format!("{cmd} {args}")
                };
                ("stdio".to_owned(), full)
            } else {
                ("unconfigured".to_owned(), String::new())
            };
        let trust = v
            .get("trust")
            .and_then(serde_yaml::Value::as_str)
            .map(str::to_owned)
            .or_else(|| {
                v.get("approval")
                    .and_then(serde_yaml::Value::as_str)
                    .map(|a| format!("approval:{a}"))
            })
            .unwrap_or_else(|| "default".to_owned());
        let defer = v
            .get("defer")
            .and_then(serde_yaml::Value::as_bool)
            .unwrap_or(false);
        out.push(McpServerSummary {
            name: name.to_owned(),
            enabled,
            transport,
            target,
            trust,
            defer,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// Lightweight live HTTP probe (`GET /models`) used by `hsr fallback check --live`.
/// Returns `Ok((status_code, latency_ms))` on HTTP 2xx or `Err((status_opt, latency_ms, message))`.
pub async fn probe_models_endpoint(
    base_url: &str,
    provider: &str,
    api_key: Option<&str>,
    timeout: std::time::Duration,
) -> Result<(u16, u64), (Option<u16>, u64, String)> {
    let client = reqwest::Client::builder()
        .timeout(timeout)
        .build()
        .map_err(|e| (None, 0, format!("failed to build HTTP client: {e}")))?;
    let trimmed = base_url.trim_end_matches('/');
    let url = if provider == "anthropic" {
        if trimmed.ends_with("/v1") {
            format!("{trimmed}/models")
        } else {
            format!("{trimmed}/v1/models")
        }
    } else {
        format!("{trimmed}/models")
    };
    let mut req = client.get(&url).timeout(timeout);
    if let Some(key) = api_key.map(str::trim).filter(|k| !k.is_empty()) {
        if provider == "anthropic" {
            req = req
                .header("x-api-key", key)
                .header("anthropic-version", "2023-06-01");
        } else {
            req = req.bearer_auth(key);
        }
    }
    let started = std::time::Instant::now();
    match req.send().await {
        Ok(resp) => {
            let status = resp.status();
            let elapsed = started.elapsed().as_millis() as u64;
            if status.is_success() {
                Ok((status.as_u16(), elapsed))
            } else {
                Err((
                    Some(status.as_u16()),
                    elapsed,
                    format!("HTTP {}", status.as_u16()),
                ))
            }
        }
        Err(err) => {
            let elapsed = started.elapsed().as_millis() as u64;
            Err((None, elapsed, err.to_string()))
        }
    }
}

#[cfg(test)]
mod mcp_tests {
    use super::*;

    #[test]
    fn parses_stdio_servers_and_expands_profile_variables() {
        let config: serde_yaml::Value = serde_yaml::from_str(
            "mcp_servers:\n  a:\n    command: run\n    args: ['--key=${TOKEN}', '${UNSET_VAR_X}']\n    env: {K: '${TOKEN}', N: 5}\n    timeout: 7\n  off:\n    command: x\n    enabled: false\n  remote:\n    url: https://example.test/mcp\n    headers: {Authorization: 'Bearer ${TOKEN}', N: 1}\n  empty: {}\n",
        )
        .unwrap();
        let secrets = HashMap::from([("TOKEN".to_owned(), "t0".to_owned())]);
        let servers = mcp_servers(&config, &secrets, None);
        assert_eq!(servers.len(), 2);
        let remote = &servers[1];
        assert_eq!(remote.url.as_deref(), Some("https://example.test/mcp"));
        assert_eq!(remote.headers["Authorization"], "Bearer t0");
        assert!(remote.command.is_empty() && !remote.headers.contains_key("N"));
        let server = &servers[0];
        assert_eq!(server.name, "a");
        assert_eq!(server.args, ["--key=t0", "${UNSET_VAR_X}"]);
        assert_eq!(server.env["K"], "t0");
        assert_eq!(server.env["N"], "5");
        assert_eq!(
            (server.timeout_secs, server.connect_timeout_secs),
            (7.0, 60)
        );
    }
}

#[cfg(test)]
mod clarify_timeout_tests {
    use super::*;

    #[test]
    fn the_clarify_timeout_prefers_the_legacy_key_then_the_agent_key() {
        let timeout = |yaml: &str| clarify_timeout(&serde_yaml::from_str(yaml).unwrap());
        assert_eq!(timeout("{}"), 90);
        assert_eq!(timeout("agent: {clarify_timeout: 30}"), 30);
        assert_eq!(
            timeout("clarify: {timeout: 5}\nagent: {clarify_timeout: 30}"),
            5
        );
        assert_eq!(timeout("agent: {clarify_timeout: 0}"), 0);
        assert_eq!(timeout("agent: {clarify_timeout: -4}"), 0);
        assert_eq!(timeout("agent: {clarify_timeout: 'soon'}"), 90);
        assert_eq!(timeout("agent: {clarify_timeout: '45'}"), 45);
    }
}

/// One endpoint declared under `providers:` (or the legacy `custom_providers:` list).
#[derive(Clone, Debug, PartialEq)]
pub struct CustomProvider {
    /// Names this entry answers to as `model.provider`: its key and its `name`, normalized.
    ids: Vec<String>,
    key: String,
    enabled: bool,
    base_url: String,
    model: String,
    catalog: Vec<String>,
    context_length: Option<usize>,
    model_context: Vec<(String, usize)>,
    api_key: Option<String>,
    key_env: Option<String>,
    api_mode: Option<String>,
    timeout_secs: Option<u64>,
    extra_body: Option<serde_json::Map<String, serde_json::Value>>,
    extra_headers: Vec<(String, String)>,
}

/// How the reference compares provider names: lower case, spaces as hyphens.
fn provider_id(name: &str) -> String {
    name.trim().to_lowercase().replace(' ', "-")
}

fn canonical_api_mode(mode: &str) -> String {
    match mode.trim().to_lowercase().as_str() {
        "openai" | "openai_chat" | "openai-chat" | "chat-completions" | "chatcompletions" => {
            "chat_completions".into()
        }
        "responses" | "openai_responses" | "openai-responses" => "codex_responses".into(),
        "anthropic" | "anthropic-messages" | "messages" => "anthropic_messages".into(),
        _ => mode.trim().to_owned(),
    }
}

fn custom_providers(config: &serde_yaml::Value) -> Vec<CustomProvider> {
    let legacy = match config.get("custom_providers") {
        Some(serde_yaml::Value::Sequence(entries)) => entries.iter().collect(),
        _ => Vec::new(),
    };
    let current = match config.get("providers") {
        Some(serde_yaml::Value::Mapping(entries)) => entries
            .iter()
            .map(|(key, entry)| (key.as_str().map(str::to_owned), entry))
            .collect(),
        _ => Vec::new(),
    };
    let entries = legacy.into_iter().map(|entry| (None, entry)).chain(current);
    entries
        .filter_map(|(key, entry)| custom_provider(key.as_deref(), entry))
        .collect()
}

/// camelCase spellings the reference maps onto the snake_case keys of a provider entry when the
/// snake_case one is absent (`providers.<name>.baseUrl` and friends).
const CAMEL_ALIASES: [(&str, &str); 9] = [
    ("apiKey", "api_key"),
    ("baseUrl", "base_url"),
    ("apiMode", "api_mode"),
    ("keyEnv", "key_env"),
    ("apiKeyEnv", "key_env"),
    ("defaultModel", "default_model"),
    ("contextLength", "context_length"),
    ("rateLimitDelay", "rate_limit_delay"),
    ("sessionAffinityHeader", "session_affinity_header"),
];

fn with_snake_case_keys(entry: &serde_yaml::Value) -> serde_yaml::Value {
    let mut entry = entry.clone();
    if let Some(map) = entry.as_mapping_mut() {
        for (camel, snake) in CAMEL_ALIASES {
            if map.contains_key(camel) && !map.contains_key(snake) {
                if let Some(value) = map.get(camel).cloned() {
                    map.insert(snake.into(), value);
                }
            }
        }
    }
    entry
}

/// `is_provider_enabled`: absent means enabled; a string is enabled unless it is one of the false
/// words; anything else follows Python truthiness (so `0` and an empty value disable the entry).
fn provider_enabled(flag: Option<&serde_yaml::Value>) -> bool {
    use serde_yaml::Value;
    match flag {
        None => true,
        Some(Value::Bool(on)) => *on,
        Some(Value::String(word)) => !matches!(
            word.trim().to_lowercase().as_str(),
            "false" | "0" | "no" | "off"
        ),
        Some(Value::Null) => false,
        Some(Value::Number(number)) => number.as_f64().is_none_or(|n| n != 0.0),
        Some(Value::Sequence(items)) => !items.is_empty(),
        Some(Value::Mapping(map)) => !map.is_empty(),
        Some(Value::Tagged(_)) => true,
    }
}

fn custom_provider(key: Option<&str>, entry: &serde_yaml::Value) -> Option<CustomProvider> {
    let entry = &with_snake_case_keys(entry);
    let text = |names: &[&str]| {
        names.iter().find_map(|name| {
            entry
                .get(*name)
                .and_then(serde_yaml::Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
        })
    };
    let base_url = text(&["base_url", "url", "api"])?;
    // A provider needs a name, from the entry or its key.
    let key = key.map(str::trim).filter(|key| !key.is_empty());
    let name = text(&["name"]).or(key)?;
    let enabled = provider_enabled(entry.get("enabled"));
    let extra_body = entry
        .get("extra_body")
        .and_then(|body| serde_json::to_value(body).ok())
        .and_then(|body| match body {
            serde_json::Value::Object(map) if !map.is_empty() => Some(map),
            _ => None,
        });
    let catalog = match entry.get("models") {
        Some(serde_yaml::Value::Mapping(models)) => models
            .keys()
            .filter_map(|name| name.as_str())
            .map(|name| name.trim().to_lowercase())
            .collect(),
        Some(serde_yaml::Value::Sequence(models)) => models
            .iter()
            .filter_map(|name| name.as_str())
            .map(|name| name.trim().to_lowercase())
            .collect(),
        _ => Vec::new(),
    };
    let mut ids = vec![provider_id(name)];
    if let Some(key) = key {
        ids.push(provider_id(key));
    }
    Some(CustomProvider {
        ids,
        key: key.unwrap_or(name).to_owned(),
        enabled,
        base_url: base_url.trim_end_matches('/').to_owned(),
        model: text(&["model", "default_model"]).unwrap_or("").to_owned(),
        catalog,
        context_length: entry.get("context_length").and_then(positive),
        model_context: match entry.get("models") {
            Some(serde_yaml::Value::Mapping(models)) => models
                .iter()
                .filter_map(|(name, settings)| {
                    Some((
                        name.as_str()?.trim().to_owned(),
                        positive(settings.get("context_length")?)?,
                    ))
                })
                .collect(),
            _ => Vec::new(),
        },
        api_key: text(&["api_key"]).map(str::to_owned),
        key_env: text(&["key_env", "api_key_env"]).map(str::to_owned),
        api_mode: text(&["api_mode", "transport"]).map(canonical_api_mode),
        timeout_secs: entry
            .get("timeout")
            .or_else(|| entry.get("timeout_secs"))
            .and_then(parse_timeout_secs),
        extra_body,
        extra_headers: entry
            .get("extra_headers")
            .and_then(serde_yaml::Value::as_mapping)
            .map(|headers| {
                headers
                    .iter()
                    .filter_map(|(name, value)| {
                        let name = scalar_text(name)?;
                        Some((name, scalar_text(value)?))
                    })
                    .collect()
            })
            .unwrap_or_default(),
    })
}

/// A scalar as the reference's `str()` shows it; null and collections are dropped.
fn scalar_text(value: &serde_yaml::Value) -> Option<String> {
    match value {
        serde_yaml::Value::String(text) => Some(text.clone()),
        serde_yaml::Value::Bool(flag) => Some(if *flag { "True" } else { "False" }.into()),
        serde_yaml::Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

/// The entry a `model.provider` of `name` or `custom:name` selects.
fn named_provider<'a>(entries: &'a [CustomProvider], provider: &str) -> Option<&'a CustomProvider> {
    let id = provider_id(provider);
    let id = id.strip_prefix("custom:").unwrap_or(&id);
    entries
        .iter()
        .find(|entry| entry.ids.iter().any(|known| known == id))
}

fn positive(value: &serde_yaml::Value) -> Option<usize> {
    value
        .as_u64()
        .or_else(|| value.as_str()?.trim().parse().ok())
        .filter(|window| *window > 0)
        .and_then(|window| usize::try_from(window).ok())
}

/// `model_overrides:` as far as the port uses it: `context_window` per provider and model, the
/// `_default` entries of a provider and the global one.
#[derive(Clone, Debug, Default)]
pub struct ModelOverrides {
    root: serde_yaml::Mapping,
}

impl ModelOverrides {
    fn from_config(config: &serde_yaml::Value) -> Self {
        Self {
            root: config
                .get("model_overrides")
                .and_then(serde_yaml::Value::as_mapping)
                .cloned()
                .unwrap_or_default(),
        }
    }

    fn section(&self, provider: &str) -> Option<&serde_yaml::Mapping> {
        self.root.get(provider.trim())?.as_mapping()
    }

    /// The window an entry of exactly this provider and model sets (exact name first, then
    /// case-insensitively, never `_default`).
    pub fn explicit_window(&self, provider: &str, model: &str) -> Option<usize> {
        let model = model.trim();
        let section = self.section(provider)?;
        if model.is_empty() {
            return None;
        }
        let entry = section
            .get(model)
            .filter(|entry| entry.is_mapping())
            .or_else(|| {
                section.iter().find_map(|(name, entry)| {
                    let name = name.as_str()?;
                    (name != "_default"
                        && name.to_lowercase() == model.to_lowercase()
                        && entry.is_mapping())
                    .then_some(entry)
                })
            })?;
        window(entry)
    }

    /// The fill-gap window: the provider's `_default`, else the global one. The reference applies
    /// it only when its model catalog misses, which the port, having no catalog, always does.
    pub fn default_window(&self, provider: &str) -> Option<usize> {
        self.section(provider)
            .and_then(|section| section.get("_default"))
            .filter(|entry| entry.is_mapping())
            .or_else(|| self.root.get("_default").filter(|entry| entry.is_mapping()))
            .and_then(window)
    }
}

/// `int(entry["context_window"])` when positive.
fn window(entry: &serde_yaml::Value) -> Option<usize> {
    let raw = entry.get("context_window")?;
    let number = match raw {
        serde_yaml::Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|value| value as i64))?,
        serde_yaml::Value::String(text) => text.trim().parse::<i64>().ok()?,
        serde_yaml::Value::Bool(flag) => i64::from(*flag),
        _ => return None,
    };
    usize::try_from(number).ok().filter(|value| *value > 0)
}

/// The context window an entry for `base_url` declares for `model`: a per-model value first,
/// then the entry's own.
pub fn custom_context_length(
    entries: &[CustomProvider],
    base_url: &str,
    model: &str,
) -> Option<usize> {
    let target = base_url.trim().trim_end_matches('/');
    let model = model.trim();
    let matching = || {
        entries
            .iter()
            .filter(move |entry| entry.enabled && entry.base_url == target)
    };
    matching()
        .find_map(|entry| {
            entry
                .model_context
                .iter()
                .find_map(|(name, window)| (*name == model).then_some(*window))
        })
        .or_else(|| matching().find_map(|entry| entry.context_length))
}

/// `extra_headers` of the first enabled entry for `base_url` that declares any.
pub fn custom_extra_headers(entries: &[CustomProvider], base_url: &str) -> Vec<(String, String)> {
    let target = base_url.trim().trim_end_matches('/');
    entries
        .iter()
        .filter(|entry| entry.enabled && entry.base_url == target)
        .find(|entry| !entry.extra_headers.is_empty())
        .map(|entry| entry.extra_headers.clone())
        .unwrap_or_default()
}

/// The entry whose `extra_body` applies to the `custom` provider at `base_url` running `model`:
/// the first entry that names this model (or lists it in its catalog), else the first entry
/// without a model.
fn extra_body_entry<'a>(
    entries: &'a [CustomProvider],
    base_url: &str,
    model: &str,
) -> Option<&'a CustomProvider> {
    let target = base_url.trim().trim_end_matches('/');
    let model = model.trim().to_lowercase();
    let mut fallback = None;
    for entry in entries.iter().filter(|entry| entry.base_url == target) {
        if entry.extra_body.is_none() || !entry.enabled {
            continue;
        }
        if entry.model.is_empty() {
            fallback.get_or_insert(entry);
        } else if entry.catalog.contains(&model) || entry.model.to_lowercase() == model {
            return Some(entry);
        }
    }
    fallback
}

/// The `extra_body` for the `custom` provider at `base_url` running `model`.
pub fn custom_extra_body(
    entries: &[CustomProvider],
    base_url: &str,
    model: &str,
) -> Option<serde_json::Map<String, serde_json::Value>> {
    extra_body_entry(entries, base_url, model).and_then(|entry| entry.extra_body.clone())
}

/// The name of the entry supplying the applied `extra_body` and the top-level keys of that body
/// (never the values).
pub fn custom_extra_body_source(
    entries: &[CustomProvider],
    base_url: &str,
    model: &str,
) -> Option<(String, Vec<String>)> {
    let entry = extra_body_entry(entries, base_url, model)?;
    let keys = entry.extra_body.as_ref()?.keys().cloned().collect();
    Some((entry.key.clone(), keys))
}

/// Keys the reference does not read but users expect to work: `extra_body`, `extras` and
/// `api_kwargs` under `model:` or at the top level, and `reasoning.effort` / `model.reasoning_effort`.
pub fn misplaced_endpoint_keys(config: &serde_yaml::Value) -> Vec<String> {
    let mut found = Vec::new();
    for key in ["extra_body", "extras", "api_kwargs"] {
        if config
            .get("model")
            .is_some_and(|model| model.get(key).is_some())
        {
            found.push(format!("model.{key}"));
        }
        if config.get(key).is_some() {
            found.push(key.to_owned());
        }
    }
    if config
        .get("model")
        .is_some_and(|model| model.get("reasoning_effort").is_some())
    {
        found.push("model.reasoning_effort".to_owned());
    }
    if config
        .get("reasoning")
        .is_some_and(|reasoning| reasoning.get("effort").is_some())
    {
        found.push("reasoning.effort".to_owned());
    }
    found
}

/// Warnings for a `custom` (or named custom) route whose configured request fields would not be
/// sent. Names and URLs only; never keys or header values.
pub fn custom_endpoint_warnings(
    misplaced: &[String],
    entries: &[CustomProvider],
    base_url: &str,
    model: &str,
) -> Vec<String> {
    let mut warnings = Vec::new();
    let active = base_url.trim().trim_end_matches('/');
    for key in misplaced {
        if key == "reasoning.effort" || key == "model.reasoning_effort" {
            warnings.push(format!(
                "{key} is not used; set agent.reasoning_effort (or agent.reasoning_overrides) instead."
            ));
        } else {
            warnings.push(format!(
                "{key} in config.yaml is not sent to the endpoint; put it under providers.<name>.extra_body (or custom_providers[].extra_body) with a base_url equal to the active one ({active})."
            ));
        }
    }
    if extra_body_entry(entries, base_url, model).is_none() {
        let unmatched: Vec<String> = entries
            .iter()
            .filter(|entry| entry.enabled && entry.extra_body.is_some())
            .map(|entry| {
                if entry.base_url == active {
                    format!(
                        "providers.{} ({}, model {})",
                        entry.key, entry.base_url, entry.model
                    )
                } else {
                    format!("providers.{} ({})", entry.key, entry.base_url)
                }
            })
            .collect();
        if !unmatched.is_empty() {
            warnings.push(format!(
                "extra_body of {} is not applied: the active base URL is {active} (model {}); an entry applies only when its base_url equals the active one and its model matches or is unset.",
                unmatched.join(", "),
                model.trim()
            ));
        }
    }
    warnings
}

#[cfg(test)]
mod expansion_tests {
    use super::*;

    #[test]
    fn references_expand_like_the_reference() {
        let secrets = HashMap::from([("KEY".to_owned(), "v".to_owned())]);
        let cases = [
            ("a-${KEY}-b", "a-v-b"),
            ("${env:KEY}", "v"),
            ("${ env:KEY }", "v"),
            ("${ KEY }", "v"),
            ("${NOPE_X}", "${NOPE_X}"),
            ("${env:NOPE_X}", "${env:NOPE_X}"),
            ("${vault:KEY}", "${vault:KEY}"),
            ("${env:}", "${env:}"),
            ("${}", "${}"),
            ("${KEY", "${KEY"),
            ("$KEY", "$KEY"),
        ];
        for (input, expected) in cases {
            assert_eq!(expand_env(input, &secrets), expected, "{input}");
        }
        let mut config: serde_yaml::Value =
            serde_yaml::from_str("${KEY}: ${KEY}\nlist: ['${KEY}', 3]\n").unwrap();
        expand_config(&mut config, &secrets);
        assert_eq!(config["${KEY}"], "v");
        assert_eq!(config["list"][0], "v");
        assert_eq!(config["list"][1], 3);
    }
}

#[cfg(test)]
mod custom_provider_tests {
    use super::*;

    fn diagnostics(yaml: &str, url: &str, model: &str) -> Vec<String> {
        let config: serde_yaml::Value = serde_yaml::from_str(yaml).unwrap();
        custom_endpoint_warnings(
            &misplaced_endpoint_keys(&config),
            &custom_providers(&config),
            url,
            model,
        )
    }

    #[test]
    fn misplaced_extra_body_is_reported_with_its_key() {
        for key in ["extra_body", "extras", "api_kwargs"] {
            let under_model = diagnostics(
                &format!("model: {{default: m, {key}: {{a: 1}}}}\n"),
                "http://h/v1",
                "m",
            );
            assert_eq!(under_model.len(), 1, "{under_model:?}");
            assert!(under_model[0].starts_with(&format!("model.{key} ")));
            assert!(under_model[0].contains("providers.<name>.extra_body"));
            assert!(under_model[0].contains("http://h/v1"));
            let top = diagnostics(&format!("{key}: {{a: 1}}\n"), "http://h/v1", "m");
            assert_eq!(top.len(), 1, "{top:?}");
            assert!(top[0].starts_with(&format!("{key} ")));
        }
    }

    #[test]
    fn an_unmatched_entry_is_listed_against_the_active_url() {
        let yaml = "providers:\n  polyus:\n    base_url: https://a/v1\n    api_key: SECRET\n    extra_body: {k: 1}\n  off:\n    enabled: false\n    base_url: https://b/v1\n    extra_body: {k: 2}\n";
        let warnings = diagnostics(yaml, "http://127.0.0.1:18081/v1", "m");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("providers.polyus (https://a/v1)"));
        assert!(warnings[0].contains("active base URL is http://127.0.0.1:18081/v1"));
        assert!(!warnings[0].contains("off") && !warnings[0].contains("SECRET"));
    }

    #[test]
    fn a_model_mismatch_on_the_active_url_is_reported() {
        let yaml = "providers:\n  p:\n    base_url: https://a/v1\n    model: Qwen\n    extra_body: {k: 1}\n";
        assert_eq!(
            diagnostics(yaml, "https://a/v1/", "Qwen"),
            Vec::<String>::new()
        );
        let warnings = diagnostics(yaml, "https://a/v1", "other");
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("providers.p (https://a/v1, model Qwen)"));
    }

    #[test]
    fn reasoning_settings_point_to_the_agent_section() {
        let warnings = diagnostics(
            "reasoning: {effort: high}\nmodel: {reasoning_effort: low}\n",
            "http://h/v1",
            "m",
        );
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(warnings
            .iter()
            .all(|w| w.contains("agent.reasoning_effort")));
    }

    #[test]
    fn correct_configs_are_silent() {
        let ok = "providers:\n  p:\n    base_url: https://a/v1\n    extra_body: {k: 1}\nagent: {reasoning_effort: high}\n";
        assert!(diagnostics(ok, "https://a/v1/", "m").is_empty());
        let legacy = "custom_providers:\n  - {name: x, base_url: 'https://a/v1', model: m, extra_body: {k: 1}}\n";
        assert!(diagnostics(legacy, "https://a/v1", "m").is_empty());
        assert!(diagnostics("model: {default: m}\n", "https://a/v1", "m").is_empty());
        let entries = custom_providers(&serde_yaml::from_str(ok).unwrap());
        let source = custom_extra_body_source(&entries, "https://a/v1", "m");
        assert_eq!(source, Some(("p".to_owned(), vec!["k".to_owned()])));
    }

    fn entries(yaml: &str) -> Vec<CustomProvider> {
        custom_providers(&serde_yaml::from_str(yaml).unwrap())
    }

    #[test]
    fn provider_entries_accept_camel_case_keys_and_python_truthiness_for_enabled() {
        let parse = |text: &str| -> Option<CustomProvider> {
            let entry: serde_yaml::Value = serde_yaml::from_str(text).unwrap();
            custom_provider(Some("p"), &entry)
        };
        let camel = parse(
            "{baseUrl: 'https://x/v1', apiKey: k, apiMode: codex_responses, defaultModel: m, keyEnv: E}",
        )
        .unwrap();
        assert_eq!(camel.base_url, "https://x/v1");
        assert_eq!(camel.api_key.as_deref(), Some("k"));
        assert_eq!(camel.model, "m");
        assert_eq!(camel.key_env.as_deref(), Some("E"));
        assert!(camel.api_mode.is_some());
        // The snake_case key wins when both are present.
        let both = parse("{base_url: 'https://a/v1', baseUrl: 'https://b/v1'}").unwrap();
        assert_eq!(both.base_url, "https://a/v1");
        for (flag, want) in [
            ("true", true),
            ("false", false),
            ("'false'", false),
            ("'No'", false),
            ("'off'", false),
            ("'0'", false),
            ("'yes'", true),
            ("0", false),
            ("1", true),
            ("null", false),
            ("[]", false),
            ("[a]", true),
        ] {
            let entry = parse(&format!("{{base_url: 'https://x/v1', enabled: {flag}}}")).unwrap();
            assert_eq!(entry.enabled, want, "enabled: {flag}");
        }
        assert!(parse("{base_url: 'https://x/v1'}").unwrap().enabled);
    }

    #[test]
    fn only_custom_endpoints_may_run_without_a_key() {
        for custom in ["custom", "llm-api", "local"] {
            assert!(ChatSettings::keyless_endpoint(custom), "{custom}");
        }
        for vendor in ["openai", "anthropic", "novita"] {
            assert!(!ChatSettings::keyless_endpoint(vendor), "{vendor}");
        }
    }

    #[test]
    fn extra_body_follows_url_and_model() {
        let providers = entries(
            "providers:\n  a:\n    base_url: https://x/v1/\n    model: Qwen\n    extra_body: {k: 1}\n  b:\n    base_url: https://x/v1\n    extra_body: {k: 2}\n  off:\n    enabled: false\n    base_url: https://y/v1\n    extra_body: {k: 3}\n",
        );
        assert_eq!(providers.len(), 3);
        let k = |url: &str, model: &str| {
            custom_extra_body(&providers, url, model).map(|body| body["k"].clone())
        };
        assert_eq!(k("https://x/v1", "qwen"), Some(1.into()));
        assert_eq!(k("https://x/v1/", "other"), Some(2.into()));
        assert_eq!(k("https://y/v1", "m"), None);
        assert_eq!(k("https://z/v1", "m"), None);
    }
}

#[cfg(test)]
mod named_provider_tests {
    use super::*;

    /// Cases recorded from the reference's `resolve_runtime_provider`.
    #[test]
    fn named_providers_resolve_like_the_reference() {
        let cases: Vec<serde_json::Value> =
            serde_json::from_str(include_str!("../tests/fixtures/named_providers.json")).unwrap();
        for case in cases {
            let name = case["name"].as_str().unwrap();
            let home = tempfile::tempdir().unwrap();
            std::fs::write(
                home.path().join("config.yaml"),
                case["config"].as_str().unwrap(),
            )
            .unwrap();
            std::fs::write(home.path().join(".env"), "MYK=from-env\n").unwrap();
            let expected = &case["expected"];
            let loaded = load_chat_settings(Some(home.path()));
            if expected.get("error").is_some() {
                assert!(loaded.is_err(), "{name}: the reference refuses this config");
                continue;
            }
            let settings = loaded.unwrap_or_else(|error| panic!("{name}: {error}"));
            assert_eq!(
                settings.base_url.as_deref(),
                expected["base_url"].as_str(),
                "{name}"
            );
            assert_eq!(
                settings.config_api_key.as_deref(),
                expected["api_key"].as_str(),
                "{name}"
            );
            let mode = match (settings.provider, settings.responses) {
                ("anthropic", _) => "anthropic_messages",
                (_, true) => "codex_responses",
                _ => "chat_completions",
            };
            assert_eq!(mode, expected["api_mode"].as_str().unwrap(), "{name}");
        }
    }
}

#[cfg(test)]
mod auxiliary_tests {
    use super::*;

    #[test]
    fn the_compression_route_reads_its_fields() {
        let config: serde_yaml::Value = serde_yaml::from_str(
            "auxiliary:\n  compression:\n    provider: auto\n    model: summarizer\n    timeout: 30\n    extra_body: {summary_only: true}\n",
        )
        .unwrap();
        let route = AuxiliaryRoute::from_config(&config, "compression");
        assert_eq!(route.provider, None);
        assert_eq!(route.model.as_deref(), Some("summarizer"));
        assert_eq!(route.timeout_secs, Some(30));
        assert_eq!(route.extra_body["summary_only"], true);
        assert!(AuxiliaryRoute::from_config(&config, "vision").is_default());
    }
}

#[cfg(test)]
mod context_length_tests {
    use super::*;

    #[test]
    fn a_provider_entry_declares_the_window_per_model_or_for_all() {
        let config: serde_yaml::Value = serde_yaml::from_str(
            "providers:\n  a:\n    base_url: https://x/v1\n    context_length: 100000\n    models:\n      Big: {context_length: 900000}\n      plain: {}\n",
        )
        .unwrap();
        let entries = custom_providers(&config);
        assert_eq!(
            custom_context_length(&entries, "https://x/v1/", "Big"),
            Some(900_000)
        );
        // Model names are compared as written, so the entry-wide value applies.
        assert_eq!(
            custom_context_length(&entries, "https://x/v1", "big"),
            Some(100_000)
        );
        assert_eq!(
            custom_context_length(&entries, "https://x/v1", "plain"),
            Some(100_000)
        );
        assert_eq!(custom_context_length(&entries, "https://y/v1", "big"), None);
    }
}

/// The messages of a prefill file: a JSON array of message objects. A relative path is taken
/// from the profile directory. Problems are returned as warnings and give no messages.
pub fn load_prefill(path: &str, home: Option<&Path>) -> (Vec<serde_json::Value>, Option<String>) {
    let expanded = match path.strip_prefix("~/") {
        Some(rest) => {
            std::env::home_dir().map_or_else(|| PathBuf::from(path), |home| home.join(rest))
        }
        None => PathBuf::from(path),
    };
    let full = if expanded.is_absolute() {
        expanded
    } else {
        home.map_or(expanded.clone(), |home| home.join(&expanded))
    };
    if !full.exists() {
        return (
            Vec::new(),
            Some(format!(
                "Prefill messages file not found: {}",
                full.display()
            )),
        );
    }
    let loaded = std::fs::read_to_string(&full)
        .map_err(|error| error.to_string())
        .and_then(|text| {
            serde_json::from_str::<serde_json::Value>(text.trim_start_matches('\u{feff}'))
                .map_err(|error| error.to_string())
        });
    match loaded {
        Ok(serde_json::Value::Array(items)) => (
            items.into_iter().filter(|item| item.is_object()).collect(),
            None,
        ),
        Ok(_) => (
            Vec::new(),
            Some(format!(
                "Prefill messages file must contain a JSON array: {}",
                full.display()
            )),
        ),
        Err(error) => (
            Vec::new(),
            Some(format!(
                "Failed to load prefill messages from {}: {error}",
                full.display()
            )),
        ),
    }
}

#[cfg(test)]
mod model_override_tests {
    use super::*;

    #[test]
    fn windows_come_from_explicit_entries_then_defaults() {
        let config = serde_yaml::from_str(
            "model_overrides:\n  _default: {context_window: 50000}\n  custom:\n    _default: {context_window: 60000}\n    Big: {context_window: '900000'}\n    bad: {context_window: -1}\n    flag: {context_window: true}\n  openai:\n    gpt: {context_window: 1.0e5}\n",
        )
        .unwrap();
        let overrides = ModelOverrides::from_config(&config);
        assert_eq!(overrides.explicit_window("custom", "Big"), Some(900_000));
        assert_eq!(overrides.explicit_window("custom", "big"), Some(900_000));
        assert_eq!(overrides.explicit_window("custom", "bad"), None);
        assert_eq!(overrides.explicit_window("custom", "flag"), Some(1));
        assert_eq!(overrides.explicit_window("openai", "gpt"), Some(100_000));
        assert_eq!(overrides.explicit_window("anthropic", "gpt"), None);
        assert_eq!(overrides.default_window("custom"), Some(60_000));
        assert_eq!(overrides.default_window("openai"), Some(50_000));
    }
}

#[cfg(test)]
mod mcp_timeout_tests {
    use super::*;

    /// The recorded `_resolve_tool_timeout` answers for each configuration of the reference.
    #[test]
    fn the_tool_timeout_matches_the_reference_for_recorded_configurations() {
        let corpus: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/mcp_reference.json")).unwrap();
        let cases = corpus["calls"]["timeouts"].as_array().unwrap();
        assert!(cases.len() >= 15);
        for case in cases {
            let mut entry = serde_json::json!({"command": "run"});
            for (key, value) in case["server"].as_object().unwrap() {
                entry[key] = value.clone();
            }
            let mut config = serde_json::json!({"mcp_servers": {"s": entry}});
            if !case["timeouts"].is_null() {
                config["timeouts"] = case["timeouts"].clone();
            }
            let config: serde_yaml::Value = serde_yaml::to_value(&config).unwrap();
            let servers = mcp_servers(&config, &HashMap::new(), None);
            assert_eq!(
                servers[0].timeout_secs,
                case["resolved"].as_f64().unwrap(),
                "{case}"
            );
        }
    }

    #[test]
    fn aurumai_json_config_parses_api_server_image_mode_and_mcp_include() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = serde_json::json!({
            "model": {
                "provider": "custom",
                "base_url": "http://hermes-egress:8080/v1",
                "default": "gpt-4o",
                "api_key": "sess-token"
            },
            "approvals": {"mode": "off"},
            "agent": {
                "clarify_timeout": 4200,
                "system_prompt": "You work in an isolated sandbox.",
                "image_input_mode": "text"
            },
            "platform_toolsets": {"api_server": ["hermes-api-server", "clarify"]},
            "mcp_servers": {
                "aurum": {
                    "url": "http://hermes-egress:8080/mcp",
                    "headers": {"Authorization": "Bearer sess-token"},
                    "skip_preflight": true,
                    "timeout": 600,
                    "connect_timeout": 30,
                    "keepalive_interval": 1800,
                    "tools": {
                        "include": ["knowledge_search", "attach_file"],
                        "resources": false,
                        "prompts": false
                    }
                }
            },
            "platforms": {
                "api_server": {
                    "enabled": true,
                    "extra": {"host": "127.0.0.1", "port": 8642, "key": "relay-secret-key"}
                }
            }
        });
        std::fs::write(dir.path().join("config.yaml"), cfg.to_string()).unwrap();

        let settings = load_chat_settings(Some(dir.path())).unwrap();
        assert!(settings.image_input_mode_text);
        assert_eq!(settings.clarify_timeout_secs, 4200);
        assert!(settings.approvals.approve_all);
        assert!(settings.api_server.enabled);
        assert_eq!(settings.api_server.host, "127.0.0.1");
        assert_eq!(settings.api_server.port, 8642);
        assert_eq!(settings.api_server.key.as_deref(), Some("relay-secret-key"));
        assert_eq!(settings.mcp_servers.len(), 1);
        let mcp = &settings.mcp_servers[0];
        assert_eq!(mcp.name, "aurum");
        assert!(!mcp.resources);
        assert!(!mcp.prompts);
        assert_eq!(
            mcp.include.as_deref(),
            Some(&["knowledge_search".to_owned(), "attach_file".to_owned()][..])
        );

        let policy = load_tool_policy(Some(dir.path()), "api_server").unwrap();
        assert!(policy.allows("clarify"));
        assert!(policy.allows("terminal"));
    }

    #[test]
    fn allow_all_users_without_admin_users_does_not_grant_admin() {
        let mut tg = TelegramSettings {
            allow_all_users: true,
            ..Default::default()
        };
        assert!(tg.is_user_allowed(42));
        assert!(!tg.is_user_admin(42));
        tg.admin_users = vec![100];
        assert!(tg.is_user_admin(100));
        assert!(!tg.is_user_admin(42));
        // Closed allowlist without explicit admin_users still grants admin to listed owners.
        let tg_closed = TelegramSettings {
            allowed_users: vec![7],
            ..Default::default()
        };
        assert!(tg_closed.is_user_admin(7));
        assert!(!tg_closed.is_user_admin(8));

        let mut dc = DiscordSettings {
            allow_all_users: true,
            ..Default::default()
        };
        assert!(dc.is_user_allowed("u1"));
        assert!(!dc.is_user_admin("u1"));
        dc.admin_users = vec!["u_admin".to_owned()];
        assert!(dc.is_user_admin("u_admin"));
        assert!(!dc.is_user_admin("u1"));

        let mut sl = SlackSettings {
            allow_all_users: true,
            ..Default::default()
        };
        assert!(sl.is_user_allowed("U1"));
        assert!(!sl.is_user_admin("U1"));
        sl.admin_users = vec!["U_ADMIN".to_owned()];
        assert!(sl.is_user_admin("U_ADMIN"));
        assert!(!sl.is_user_admin("U1"));
    }

    #[test]
    fn model_timeout_precedence_and_parsing() {
        // 1. `model.timeout` wins over provider timeout, `timeouts.model`, and `.env`.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".env"), "HERMES_API_TIMEOUT=450\n").unwrap();
        std::fs::write(
            dir.path().join("config.yaml"),
            r#"
providers:
  slow_local:
    base_url: http://127.0.0.1:8080/v1
    model: local-qwen
    timeout: 720
model:
  provider: slow_local
  timeout: 900
timeouts:
  model: 500
fallback_model:
  - provider: custom
    model: backup
    base_url: http://127.0.0.1:8081/v1
    timeout: 330
"#,
        )
        .unwrap();
        let settings = load_chat_settings(Some(dir.path())).unwrap();
        assert_eq!(settings.model_timeout_secs, Some(900));
        assert_eq!(settings.fallbacks.len(), 1);
        assert_eq!(settings.fallbacks[0].timeout_secs, Some(330));

        // 2. Named provider's `timeout` wins when `model.timeout` is unset.
        std::fs::write(
            dir.path().join("config.yaml"),
            r#"
providers:
  slow_local:
    base_url: http://127.0.0.1:8080/v1
    model: local-qwen
    timeout: 720
model:
  provider: slow_local
timeouts:
  model: 500
"#,
        )
        .unwrap();
        let settings = load_chat_settings(Some(dir.path())).unwrap();
        assert_eq!(settings.model_timeout_secs, Some(720));

        // 3. `timeouts.model` wins over `.env` when neither `model.timeout` nor provider sets it.
        std::fs::write(
            dir.path().join("config.yaml"),
            "model:\n  default: m\ntimeouts:\n  model: '500'\n",
        )
        .unwrap();
        let settings = load_chat_settings(Some(dir.path())).unwrap();
        assert_eq!(settings.model_timeout_secs, Some(500));

        // 4. `.env` fallback (`HERMES_API_TIMEOUT`) applies when config leaves timeout unset.
        std::fs::write(dir.path().join("config.yaml"), "model:\n  default: m\n").unwrap();
        let settings = load_chat_settings(Some(dir.path())).unwrap();
        assert_eq!(settings.model_timeout_secs, Some(450));

        // 5. Zero, negative, or invalid values are ignored (falls back to DEFAULT_MODEL_TIMEOUT_SECS).
        std::fs::remove_file(dir.path().join(".env")).unwrap();
        std::fs::write(
            dir.path().join("config.yaml"),
            "model:\n  default: m\n  timeout: 0\ntimeouts:\n  model: nope\n",
        )
        .unwrap();
        let settings = load_chat_settings(Some(dir.path())).unwrap();
        assert_eq!(settings.model_timeout_secs, None);
        assert_eq!(DEFAULT_MODEL_TIMEOUT_SECS, 600);
    }

    #[test]
    fn example_config_yaml_parses_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let raw = include_str!("../../../examples/config.yaml");
        std::fs::write(dir.path().join("config.yaml"), raw).unwrap();
        let settings = load_chat_settings(Some(dir.path())).unwrap();
        assert!(
            settings.misplaced_keys.is_empty(),
            "examples/config.yaml must not contain misplaced keys: {:?}",
            settings.misplaced_keys
        );
        assert_eq!(
            settings.model_timeout_secs,
            Some(DEFAULT_MODEL_TIMEOUT_SECS)
        );
        assert!(settings.streaming);
    }

    #[test]
    fn python_engine_reads_config_and_allows_profile_env_override() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.yaml"),
            "code_execution:\n  python_engine: \" system \"\n",
        )
        .unwrap();
        let settings = load_chat_settings(Some(dir.path())).unwrap();
        assert_eq!(
            settings.terminal_env.python_engine.as_deref(),
            Some("system")
        );

        std::fs::write(dir.path().join(".env"), "HERMES_PYTHON_ENGINE= cpython \n").unwrap();
        let settings = load_chat_settings(Some(dir.path())).unwrap();
        assert_eq!(
            settings.terminal_env.python_engine.as_deref(),
            Some("cpython")
        );

        std::fs::write(dir.path().join(".env"), "HERMES_PYTHON_ENGINE=   \n").unwrap();
        let settings = load_chat_settings(Some(dir.path())).unwrap();
        assert_eq!(
            settings.terminal_env.python_engine.as_deref(),
            Some("system")
        );
    }
}
