use std::ffi::OsString;
use std::future::Future;
use std::io::{self, Write};
use std::path::Path;
use std::time::Duration;

use clap::{Args, ValueEnum};
use hermes_runtime::config::{
    load_chat_settings, CompactionSettings, ResumeDisplaySettings, TerminalOscSettings,
    UiModeSetting,
};
use hermes_runtime::mcp::{McpClients, McpPool, McpServerConfig};
use hermes_runtime::memory_tool::MemorySettings;
use hermes_runtime::prompt::PromptSettings;
use hermes_runtime::providers::profiles;
use hermes_runtime::providers::{
    AnthropicProvider, BedrockProvider, OpenAiProvider, Provider, ProviderError, ResponsesProvider,
};
use hermes_runtime::storage::{backup_sessions_if_due, SessionWriter};
use hermes_runtime::tool_policy::ToolPolicy;
use hermes_runtime::turn::{
    run_turn_keeping_failure, until_cancelled, ApprovalDecision, ApprovalRequest, CompactionGuard,
    CompactionOutcome, CompactionTrigger, ModelRoute, TurnError, TurnEvent, TurnOptions,
    TurnOutcome,
};
use hermes_runtime::web_tools::WebSettings;
use hermes_runtime::BrowserSettings;
use serde::{Deserialize, Serialize};
use tokio::task::block_in_place;
use tokio::time::{interval_at, Instant};

/// The route of the compression summary from `auxiliary.compression`, or `None` when the main
/// route does the work. Whatever the section leaves out is taken from the main route when the
/// endpoint is the same, and must be given otherwise.
fn summary_route(
    settings: &hermes_runtime::config::ChatSettings,
    main_url: &str,
    main_key: &str,
) -> Result<Option<Route>, String> {
    side_route(
        settings,
        &settings.compression_route,
        "auxiliary.compression",
        main_url,
        main_key,
        false,
    )
}

/// The route of a side task from its config section. With `inherit_key`, a section that names
/// only an endpoint (a direct `base_url`) keeps using the main route's key, as `delegation` does.
fn side_route(
    settings: &hermes_runtime::config::ChatSettings,
    aux: &hermes_runtime::config::AuxiliaryRoute,
    label: &str,
    main_url: &str,
    main_key: &str,
    inherit_key: bool,
) -> Result<Option<Route>, String> {
    use hermes_runtime::config::{default_base_url, resolve_provider};
    if aux.is_default() {
        return Ok(None);
    }
    let name = match (&aux.provider, &aux.base_url) {
        (Some(provider), _) => provider.as_str(),
        (None, Some(_)) => "custom",
        (None, None) => settings.provider,
    };
    let Some((provider, default_responses)) = resolve_provider(name) else {
        return Err(format!("{label}.provider '{name}' is not supported"));
    };
    let base_url = aux
        .base_url
        .clone()
        .or_else(|| (provider == settings.provider).then(|| main_url.to_owned()))
        .or_else(|| default_base_url(provider).map(str::to_owned))
        .ok_or_else(|| format!("{label} needs base_url for this provider"))?;
    let same_endpoint = provider == settings.provider
        && base_url.trim_end_matches('/') == main_url.trim_end_matches('/');
    let model = match (&aux.model, same_endpoint) {
        (Some(model), _) => Some(model.clone()),
        (None, true) => None,
        (None, false) => {
            return Err(format!(
                "{label}.model is required when it uses another endpoint"
            ))
        }
    };
    let key_from_env = aux
        .key_env
        .as_deref()
        .and_then(|name| settings.secret(name));
    let api_key = aux
        .api_key
        .clone()
        .or(key_from_env)
        .or_else(|| {
            (same_endpoint
                || (inherit_key && aux.provider.as_deref().is_none_or(|name| name == "custom")))
            .then(|| main_key.to_owned())
        })
        .or_else(|| settings.vendor_key_for(provider, &base_url))
        .unwrap_or_default();
    let responses = match aux.api_mode.as_deref() {
        Some("codex_responses") => true,
        Some("chat_completions") => false,
        _ if same_endpoint => settings.responses,
        _ => default_responses,
    };
    let mut extras = hermes_runtime::providers::Extras {
        body: aux.extra_body.clone(),
        headers: Vec::new(),
    };
    if same_endpoint {
        extras.headers = settings.default_headers.clone();
    }
    for (name, value) in
        hermes_runtime::config::custom_extra_headers(&settings.custom_providers, &base_url)
    {
        extras
            .headers
            .retain(|(known, _)| !known.eq_ignore_ascii_case(&name));
        extras.headers.push((name, value));
    }
    Ok(Some(Route {
        model,
        provider: provider.into(),
        responses,
        base_url,
        api_key,
        extras,
        reasoning: Default::default(),
        timeout_secs: aux.timeout_secs.or(settings.model_timeout_secs),
        openai_native_web_search: false,
        bedrock_region: (provider == "bedrock").then(|| {
            hermes_runtime::providers::bedrock::resolve_bedrock_region(
                &settings.bedrock,
                settings.secrets(),
            )
        }),
        bedrock_auth: (provider == "bedrock")
            .then(|| hermes_runtime::providers::bedrock::resolve_aws_auth(settings.secrets()).ok())
            .flatten(),
        bedrock_guardrail: (provider == "bedrock")
            .then(|| settings.bedrock.guardrail_config())
            .flatten(),
        streaming: settings.streaming,
        prompt_cache_ttl: settings.prompt_cache_ttl,
    }))
}

/// What to do when the provider is not set up yet.
const SETUP_HINT: &str = "Run `hsr setup` to configure your profile interactively (or use `hsr config set model.provider custom`, `hsr config set model.base_url <url>`, `hsr config set model.default <model>` and set HERMES_API_KEY in .env; --base-url, --model and --api-key override for one run).";

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum UiModeArg {
    Auto,
    Inline,
    Tui,
    Plain,
}

impl From<UiModeArg> for UiModeSetting {
    fn from(arg: UiModeArg) -> Self {
        match arg {
            UiModeArg::Auto => Self::Auto,
            UiModeArg::Inline => Self::Inline,
            UiModeArg::Tui => Self::Tui,
            UiModeArg::Plain => Self::Plain,
        }
    }
}

#[derive(Args)]
pub struct ChatArgs {
    /// The request to run. Without it, an interactive conversation starts.
    #[arg(short, long)]
    query: Option<String>,
    #[arg(long)]
    oneshot: bool,
    /// Save a completed turn as a new session in the selected profile.
    #[arg(long)]
    save_session: bool,
    /// Continue a saved session and append a completed turn.
    #[arg(short = 'r', long, conflicts_with_all = ["save_session", "continue_last"])]
    resume: Option<String>,
    /// Continue the most recent CLI session.
    #[arg(short = 'c', long = "continue", conflicts_with = "save_session")]
    continue_last: bool,
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    max_turns: Option<u32>,
    #[arg(long, env = "HERMES_BASE_URL")]
    base_url: Option<String>,
    #[arg(long, env = "HERMES_MODEL")]
    model: Option<String>,
    #[arg(long, env = "HERMES_API_KEY", hide_env_values = true)]
    api_key: Option<String>,
    /// Approve every file change and command without asking, except what `approvals.deny` names.
    #[arg(long)]
    yolo: bool,
    /// Append what the turn sent, received and ran to this file, one JSON object per line.
    #[arg(long, env = "HERMES_DEBUG_LOG", value_name = "FILE")]
    debug_log: Option<OsString>,
    /// Emit versioned JSON Lines events on stdout instead of plain text (requires --query).
    #[arg(long)]
    pub events_json: bool,
    /// Interactive console interface mode: auto, inline, tui, or plain.
    #[arg(long, value_enum, env = "HERMES_UI")]
    pub ui: Option<UiModeArg>,
}

#[cfg(test)]
impl ChatArgs {
    pub fn for_test(base_url: &str, model: &str, api_key: &str) -> Self {
        Self {
            query: None,
            oneshot: false,
            save_session: false,
            resume: None,
            continue_last: false,
            max_turns: None,
            base_url: Some(base_url.to_owned()),
            model: Some(model.to_owned()),
            api_key: Some(api_key.to_owned()),
            yolo: false,
            debug_log: None,
            events_json: false,
            ui: None,
        }
    }
}

pub const EVENTS_JSON_VERSION: u32 = 1;

pub fn json_event(kind: &str, mut fields: serde_json::Map<String, serde_json::Value>) -> String {
    let mut payload = serde_json::Map::new();
    payload.insert("version".into(), serde_json::json!(EVENTS_JSON_VERSION));
    payload.insert("event".into(), serde_json::json!(kind));
    payload.append(&mut fields);
    let mut line = serde_json::Value::Object(payload).to_string();
    line.push('\n');
    line
}

pub fn json_warning(message: &str) -> String {
    let mut fields = serde_json::Map::new();
    fields.insert("message".into(), serde_json::json!(message));
    json_event("warning", fields)
}

pub fn json_error(message: &str) -> String {
    let mut fields = serde_json::Map::new();
    fields.insert("message".into(), serde_json::json!(message));
    json_event("error", fields)
}

pub fn json_cancelled(exit_code: u8) -> String {
    let mut fields = serde_json::Map::new();
    fields.insert("exit_code".into(), serde_json::json!(exit_code));
    json_event("cancelled", fields)
}

pub fn json_done(exit_code: u8, status: &str) -> String {
    let mut fields = serde_json::Map::new();
    fields.insert("exit_code".into(), serde_json::json!(exit_code));
    fields.insert("status".into(), serde_json::json!(status));
    json_event("done", fields)
}

pub fn write_stdout_line(line: &str) {
    let mut output = io::stdout().lock();
    let _ = output.write_all(line.as_bytes());
    let _ = output.flush();
}

/// The question of a turn that starts because background work has something to tell.
pub(crate) const BACKGROUND_WAKE: &str =
    "Background work has reported. Go on with the work it was for, or tell me its result.";

/// What background work has reported since the last turn goes to the model with the question.
/// Returns the question and the reports, which a failed turn gives back.
fn with_background_reports(query: String, scope: Option<&str>) -> (String, Option<String>) {
    let reports = scope.and_then(hermes_runtime::background::take_reports);
    match &reports {
        Some(reports) => (format!("{query}\n\n{reports}"), Some(reports.clone())),
        None => (query, None),
    }
}

/// The turn that took `reports` has failed and is not in the history.
fn give_back(reports: Option<String>, scope: Option<&str>) {
    if let (Some(reports), Some(scope)) = (reports, scope) {
        hermes_runtime::background::return_reports(scope, reports);
    }
}

/// Messages for the running turn, taken before its next request to the model.
pub type UserQueue = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

#[derive(Clone, Deserialize, Serialize)]
pub struct ChatRequest {
    /// Images of the question, as canonical `image_url` parts (HTTP API).
    #[serde(default)]
    pub(crate) user_images: Vec<serde_json::Value>,
    #[serde(default)]
    events_json: bool,
    #[serde(default)]
    ui_mode: UiModeSetting,
    #[serde(default)]
    resume_display: ResumeDisplaySettings,
    #[serde(default)]
    terminal_osc: TerminalOscSettings,
    #[serde(default)]
    startup_warnings: Vec<String>,
    #[serde(default)]
    state_scope: Option<String>,
    /// What the person writes while the turn runs.
    #[serde(skip)]
    user_queue: Option<UserQueue>,
    /// Origin tag recorded in `state.db` (`"api_server"`, `"telegram"`, `"discord"`,
    /// `"slack"`, `"acp"`, or `None` for `"cli"`).
    #[serde(default)]
    session_source: Option<String>,
    /// Emit detailed tool details/error summaries, reasoning deltas, and live tool output.
    #[serde(default)]
    detailed_events: bool,
    /// Where the compression summary is made; the main route when unset.
    #[serde(default)]
    summary: Option<Route>,
    /// Where subagents run; the main route when unset.
    #[serde(default)]
    delegate: Option<Route>,
    /// Optional dedicated `auxiliary.vision` route for `vision_analyze`.
    #[serde(default)]
    vision_route: Option<Route>,
    /// Messages sent after the system prompt on every request.
    #[serde(default)]
    prefill: Vec<serde_json::Value>,
    root: OsString,
    query: String,
    resume: Option<String>,
    save_session: bool,
    max_turns: u32,
    attempts: u32,
    #[serde(default)]
    prompt: PromptSettings,
    #[serde(default)]
    compression: CompactionSettings,
    #[serde(default)]
    keep_phone_numbers: bool,
    #[serde(default = "default_stall_guards")]
    stall_guards: bool,
    #[serde(default)]
    intent_ack_continuation: hermes_runtime::stall_guards::IntentAckContinuation,
    #[serde(default)]
    debug_log: Option<OsString>,
    #[serde(default)]
    approvals: hermes_runtime::approval_policy::ApprovalSettings,
    #[serde(skip)]
    approval_policy: Option<std::sync::Arc<hermes_runtime::approval_policy::ApprovalPolicy>>,
    #[serde(default)]
    delegation: hermes_runtime::delegation::DelegationSettings,
    #[serde(default)]
    oneshot: bool,
    /// `chat -q`: one question, then exit. An interactive turn is not one.
    #[serde(default)]
    single_query: bool,
    #[serde(default)]
    approval_timeout_secs: Option<u32>,
    #[serde(default)]
    terminal_approval_timeout_secs: Option<u32>,
    #[serde(default)]
    terminal_local: bool,
    #[serde(default)]
    terminal_env: hermes_runtime::terminal::TerminalSettings,
    #[serde(default = "default_clarify_timeout")]
    clarify_timeout_secs: u32,
    #[serde(default)]
    mcp_servers: Vec<McpServerConfig>,
    #[serde(default = "default_mcp_result_size_chars")]
    mcp_result_size_chars: usize,
    #[serde(default)]
    web: WebSettings,
    #[serde(default)]
    browser: BrowserSettings,
    #[serde(default)]
    memory: MemorySettings,
    #[serde(default)]
    vision: hermes_runtime::vision_tool::VisionSettings,
    #[serde(default)]
    image_gen: hermes_runtime::image_gen::ImageGenSettings,
    #[serde(default)]
    tts: hermes_runtime::tts_tool::TtsSettings,
    #[serde(default)]
    stt: hermes_runtime::stt::SttSettings,
    #[serde(default)]
    x_search: hermes_runtime::x_search::XSearchSettings,
    #[serde(default)]
    tools: ToolPolicy,
    #[serde(default)]
    image_input_mode_text: bool,
    model_override: Option<String>,
    primary: Route,
    fallbacks: Vec<Route>,
}

fn default_clarify_timeout() -> u32 {
    90
}

fn default_stall_guards() -> bool {
    true
}

fn default_mcp_result_size_chars() -> usize {
    hermes_runtime::mcp_media::DEFAULT_MCP_RESULT_SIZE_CHARS
}

fn default_streaming() -> bool {
    true
}

#[derive(Clone, Deserialize, Serialize)]
struct Route {
    model: Option<String>,
    provider: String,
    #[serde(default)]
    responses: bool,
    base_url: String,
    api_key: String,
    #[serde(default)]
    extras: hermes_runtime::providers::Extras,
    #[serde(default)]
    reasoning: hermes_runtime::reasoning::ReasoningSettings,
    #[serde(default)]
    timeout_secs: Option<u64>,
    #[serde(default)]
    openai_native_web_search: bool,
    #[serde(default)]
    bedrock_region: Option<String>,
    #[serde(default)]
    bedrock_auth: Option<hermes_runtime::providers::bedrock::AwsAuth>,
    #[serde(default)]
    bedrock_guardrail: Option<serde_json::Value>,
    #[serde(default = "default_streaming")]
    streaming: bool,
    #[serde(default)]
    prompt_cache_ttl: hermes_runtime::config::PromptCacheTtl,
}

impl Route {
    fn open(&self, model: String, attempts: u32) -> Result<ModelRoute, String> {
        self.open_with_session(model, attempts, None)
    }

    fn open_with_session(
        &self,
        model: String,
        attempts: u32,
        session_id: Option<&str>,
    ) -> Result<ModelRoute, String> {
        let provider_name = match self.provider.as_str() {
            "custom" => "custom",
            "openai" => "openai",
            "anthropic" => "anthropic",
            "nvidia" => "nvidia",
            "bedrock" => "bedrock",
            "vertex" => "vertex",
            other => {
                if let Some((oauth_name, _)) =
                    hermes_runtime::providers::oauth::resolve_oauth_provider(other)
                {
                    oauth_name
                } else if let Some(profile) = profiles::lookup(other) {
                    profile.name.as_str()
                } else {
                    return Err("unsupported provider".into());
                }
            }
        };
        let timeout = Duration::from_secs(
            self.timeout_secs
                .unwrap_or(hermes_runtime::config::DEFAULT_MODEL_TIMEOUT_SECS),
        );
        let setup = |error| format!("provider setup failed: {error:?}");
        let provider = if provider_name == "bedrock" {
            let region = self
                .bedrock_region
                .as_deref()
                .unwrap_or(hermes_runtime::providers::bedrock::DEFAULT_BEDROCK_REGION);
            let auth = self.bedrock_auth.clone().unwrap_or_else(|| {
                hermes_runtime::providers::bedrock::AwsAuth::Bearer(self.api_key.clone())
            });
            if hermes_runtime::providers::bedrock::bedrock_openai_uses_mantle(&model) {
                let default_runtime =
                    hermes_runtime::providers::bedrock::bedrock_runtime_base_url(region);
                let mantle_url = if self.base_url.trim_end_matches('/')
                    == default_runtime.trim_end_matches('/')
                {
                    hermes_runtime::providers::bedrock::bedrock_openai_base_url(region)
                } else {
                    self.base_url.clone()
                };
                Provider::Responses(
                    ResponsesProvider::new(&mantle_url, &self.api_key, timeout)
                        .map_err(setup)?
                        .with_sigv4(region.to_owned(), auth)
                        .with_session_id(session_id.map(str::to_owned))
                        .with_extras(self.extras.clone())
                        .with_max_attempts(attempts),
                )
            } else {
                Provider::Bedrock(
                    BedrockProvider::new(&self.base_url, region, auth, timeout)
                        .map_err(setup)?
                        .with_guardrail(self.bedrock_guardrail.clone())
                        .with_extras(self.extras.clone())
                        .with_max_attempts(attempts),
                )
            }
        } else if provider_name == "anthropic" || provider_name == "minimax-oauth" {
            let is_oauth = hermes_runtime::providers::oauth::anthropic_route_is_oauth(
                &self.base_url,
                &self.api_key,
                Some(provider_name),
            );
            let cache_ttl = self
                .prompt_cache_ttl
                .anthropic_ttl(session_id.is_some())
                .map(str::to_owned);
            Provider::Anthropic(
                AnthropicProvider::new(&self.base_url, &self.api_key, timeout)
                    .map_err(setup)?
                    .with_bearer_auth(provider_name == "minimax-oauth")
                    .with_oauth_identity(is_oauth)
                    .with_cache_ttl(cache_ttl)
                    .with_extras(self.extras.clone())
                    .with_max_attempts(attempts),
            )
        } else if self.responses {
            let mut extras = self.extras.clone();
            let mut body = self
                .reasoning
                .responses_fields(&model, provider_name, &self.base_url);
            hermes_runtime::providers::merge_body_maps(&mut body, &extras.body);
            extras.body = body;
            Provider::Responses(
                ResponsesProvider::new(&self.base_url, &self.api_key, timeout)
                    .map_err(setup)?
                    .with_xai(hermes_runtime::reasoning::is_xai_responses(
                        provider_name,
                        &self.base_url,
                    ))
                    .with_openai_native_web_search(self.openai_native_web_search)
                    .with_session_id(session_id.map(str::to_owned))
                    .with_extras(extras)
                    .with_max_attempts(attempts),
            )
        } else {
            Provider::OpenAi(
                OpenAiProvider::new(&self.base_url, &self.api_key, timeout)
                    .map_err(setup)?
                    .with_strip_tool_message_names(provider_name == "nvidia")
                    .with_streaming(self.streaming)
                    .with_extras(self.extras.clone())
                    .with_max_attempts(attempts),
            )
        };
        Ok(ModelRoute {
            model,
            provider_name,
            provider,
        })
    }
}

#[derive(Deserialize, Serialize)]
pub enum Event {
    Stdout(String),
    Stderr(String),
    Approval { id: u64, request: ApprovalRequest },
    Exit(u8),
}

pub(crate) enum GatewayTurnStatus {
    Completed,
    Interrupted,
    Failed(String),
}

pub(crate) struct GatewayTurnResult {
    pub status: GatewayTurnStatus,
    /// The steps ran out: the output is the model's report on unfinished work.
    pub iteration_limit: bool,
    pub output: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

pub(crate) fn prepare_gateway_request(
    home: Option<&Path>,
    root: &Path,
    input: String,
    session_id: String,
    instructions: Option<String>,
) -> Result<ChatRequest, String> {
    prepare_platform_request(
        home,
        root,
        "api_server",
        input,
        session_id,
        instructions,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn prepare_platform_request(
    home: Option<&Path>,
    root: &Path,
    platform: &str,
    input: String,
    session_id: String,
    instructions: Option<String>,
    model_override: Option<String>,
) -> Result<ChatRequest, String> {
    prepare_platform_request_with_yolo(
        home,
        root,
        platform,
        input,
        session_id,
        instructions,
        model_override,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn prepare_platform_request_with_yolo(
    home: Option<&Path>,
    root: &Path,
    platform: &str,
    input: String,
    session_id: String,
    instructions: Option<String>,
    model_override: Option<String>,
    yolo: bool,
) -> Result<ChatRequest, String> {
    let args = ChatArgs {
        query: Some(input),
        oneshot: false,
        save_session: true,
        resume: None,
        continue_last: false,
        max_turns: None,
        base_url: None,
        model: model_override,
        api_key: None,
        yolo,
        debug_log: None,
        events_json: false,
        ui: None,
    };
    let mut request = prepare(home, args)?;
    request.root = root.as_os_str().to_os_string();
    request.single_query = false;
    request.oneshot = false;
    request.save_session = true;
    request.state_scope = Some(session_id);
    request.session_source = Some(platform.to_owned());
    request.approval_timeout_secs = Some(request.approval_timeout_secs.unwrap_or(300));
    request.tools = hermes_runtime::config::load_tool_policy(home, platform)?;
    request.prompt.memory_tool = request.tools.allows("memory");
    // Requests of the HTTP API may come from people who do not own this computer.
    if platform == "api_server" {
        request
            .terminal_env
            .code_read_scope
            .get_or_insert(hermes_runtime::terminal::CodeReadScope::Workspace);
    }
    if let Some(extra) = instructions
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
    {
        match request.prompt.ephemeral_system_prompt.as_mut() {
            Some(existing) if existing.trim() == extra || existing.contains(&extra) => {}
            Some(existing) => {
                existing.push_str("\n\n");
                existing.push_str(&extra);
            }
            None => request.prompt.ephemeral_system_prompt = Some(extra),
        }
    }
    Ok(request)
}

/// Renews the claim on a session until it is dropped.
struct LeaseKeeper(tokio::task::JoinHandle<()>);

impl LeaseKeeper {
    fn start(lease: hermes_runtime::storage::SessionLease) -> Self {
        let period = Duration::from_secs(60);
        Self(tokio::spawn(async move {
            let mut refresh = interval_at(Instant::now() + period, period);
            loop {
                refresh.tick().await;
                let lease = lease.clone();
                if let Ok(Err(error)) = tokio::task::spawn_blocking(move || lease.renew()).await {
                    eprintln!("gateway session lease renewal failed: {error}");
                }
            }
        }))
    }
}

impl Drop for LeaseKeeper {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_gateway_turn<E, A, F>(
    home: Option<&Path>,
    mut request: ChatRequest,
    session_history: &mut hermes_runtime::turn::TurnHistory,
    db_session_id: &mut Option<String>,
    caller_compaction: &mut Option<hermes_runtime::turn::CallerCompaction>,
    caller_history: Option<Vec<serde_json::Value>>,
    mcp_pool: &McpPool,
    cancel_flag: &std::sync::atomic::AtomicBool,
    mut on_event: E,
    approve: A,
) -> Result<GatewayTurnResult, String>
where
    E: FnMut(TurnEvent<'_>),
    A: FnMut(ApprovalRequest) -> F + Send,
    F: Future<Output = ApprovalDecision> + Send + 'static,
{
    let root = Path::new(&request.root);
    if !root.is_absolute() || request.max_turns == 0 {
        return Err("invalid gateway request".into());
    }
    let history_images = caller_history
        .iter()
        .flatten()
        .any(|m| m["content"].is_array());
    if request.image_input_mode_text && (history_images || !request.user_images.is_empty()) {
        return Err(
            "image input is turned off in this profile (agent.image_input_mode: text)".into(),
        );
    }
    let session_source = request.session_source.clone();
    let mut resumed_from_db = false;
    let mut writer = if let Some(home) = home {
        let prepare_new = || -> Result<SessionWriter<'_>, String> {
            let mut w = block_in_place(|| SessionWriter::prepare(home))
                .map_err(|error| error.to_string())?;
            if let Some(src) = session_source.as_deref() {
                w = w.with_source(src);
            }
            Ok(w)
        };
        if let Some(existing) = db_session_id.as_deref() {
            match block_in_place(|| SessionWriter::prepare_resume(home, existing)) {
                Ok(w) => {
                    resumed_from_db = true;
                    Some(w)
                }
                Err(_) => Some(prepare_new()?),
            }
        } else {
            Some(prepare_new()?)
        }
    } else {
        None
    };

    // Keep the claim on the session for as long as the run takes.
    let _lease = writer
        .as_ref()
        .and_then(SessionWriter::lease)
        .map(LeaseKeeper::start);

    // The stored transcript is what the save compares with and what survives a restart, so it
    // is read for every run; the copy in memory serves a session that could not be resumed.
    let mut history = match writer.as_mut().filter(|_| resumed_from_db) {
        Some(writer) => writer.take_history(),
        None => session_history.clone(),
    };
    let caller_seed = if let Some(messages) = caller_history.filter(|messages| !messages.is_empty())
    {
        // The caller's conversation replaces the stored one for this run, reusing any cached
        // summary prefix whose digest still matches the leading raw messages (issue #36).
        let seed = history.replace_messages_with_cache(messages, caller_compaction.as_ref());
        if !seed.cache_hit() {
            *caller_compaction = None;
        }
        if let Some(writer) = writer.as_mut() {
            writer.use_caller_history();
        }
        Some(seed)
    } else {
        if let Some(writer) = writer.as_mut() {
            writer.carry_history();
        }
        None
    };
    if let Some(writer) = writer.as_mut() {
        if let Some(warning) = home.and_then(|home| block_in_place(|| backup_sessions_if_due(home)))
        {
            eprintln!("{warning}");
        }
        writer.track_turn(&history, root);
    }

    let model = request
        .model_override
        .or_else(|| {
            writer
                .as_ref()
                .and_then(SessionWriter::saved_model)
                .map(str::to_owned)
        })
        .or_else(|| request.primary.model.clone())
        .filter(|value| !value.is_empty())
        .ok_or("model name is required")?;
    // Only now is the model known: a resumed session may have another one than the config.
    request.compression.infer_context_length(&model);

    let cache_scope = writer
        .as_ref()
        .and_then(SessionWriter::session_id)
        .or(request.state_scope.as_deref());
    let primary =
        request
            .primary
            .open_with_session(model.clone(), request.attempts, cache_scope)?;
    let summarizer = match &request.summary {
        Some(route) => Some(route.open(route.model.clone().unwrap_or(model), request.attempts)?),
        None => None,
    };
    let (mcp, warnings) = mcp_pool
        .acquire(
            &request.mcp_servers,
            home.map(Path::to_path_buf),
            request.mcp_result_size_chars,
        )
        .await;
    for warning in warnings {
        eprintln!("gateway MCP warning: {warning}");
    }
    let delegate_route = match &request.delegate {
        Some(route) => Some(route.open(
            route.model.clone().unwrap_or_else(|| primary.model.clone()),
            request.attempts,
        )?),
        None => None,
    };
    let vision_route = match &request.vision_route {
        Some(route) => Some(route.open(
            route.model.clone().unwrap_or_else(|| primary.model.clone()),
            request.attempts,
        )?),
        None => None,
    };
    let delegation = hermes_runtime::delegation::Delegation::new(request.delegation.clone(), false)
        .with_route(delegate_route);
    let approval_policy =
        hermes_runtime::approval_policy::ApprovalPolicy::new(request.approvals.clone());
    let options = TurnOptions {
        single_query: false,
        journal: None,
        delegation: Some(&delegation),
        system_prompt_override: None,
        ephemeral_system_prompt: request.prompt.ephemeral_system_prompt.as_deref(),
        child: None,
        delegate_depth: 0,
        cancel_flag: Some(cancel_flag),
        steer_queue: None,
        user_queue: None,
        prefill: (!request.prefill.is_empty()).then_some(request.prefill.as_slice()),
        state_scope: request.state_scope.as_deref(),
        approval_policy: Some(&approval_policy),
        image_input_mode_text: request.image_input_mode_text,
        user_images: &request.user_images,
        mcp: Some(mcp.as_ref()),
        web: Some(&request.web),
        browser: Some(&request.browser),
        memory: Some(&request.memory),
        vision: Some(&request.vision),
        vision_route: vision_route.as_ref(),
        image_gen: Some(&request.image_gen),
        tts: Some(&request.tts),
        stt: Some(&request.stt),
        x_search: Some(&request.x_search),
        tools: &request.tools,
        root,
        profile: home,
        session_id: writer.as_ref().and_then(SessionWriter::session_id),
        max_turns: request.max_turns,
        approval_timeout_secs: request.approval_timeout_secs,
        terminal_approval_timeout_secs: request.terminal_approval_timeout_secs,
        terminal_local: request.terminal_local,
        compression: Some(&request.compression),
        keep_phone_numbers: request.keep_phone_numbers,
        stall_guards: request.stall_guards,
        intent_ack_continuation: &request.intent_ack_continuation,
        summarizer: summarizer.as_ref(),
        compaction_guard: None,
        unfinished: writer.as_ref().and_then(SessionWriter::unfinished),
        terminal_env: Some(&request.terminal_env),
        clarify_timeout_secs: request.clarify_timeout_secs,
    };
    block_in_place(|| history.capture_prompt(&options, &request.prompt, &primary));
    let fallbacks = request
        .fallbacks
        .iter()
        .filter_map(|route| {
            route
                .open_with_session(route.model.clone()?, request.attempts, cache_scope)
                .ok()
        })
        .collect::<Vec<_>>();
    // A run stopped during the preparation still goes through the turn, which then ends at once
    // and leaves the question in the session.
    let cancel = Some(cancel_flag);
    let expanded = until_cancelled(
        cancel,
        hermes_runtime::context_refs::expand_context_references(
            &request.query,
            root,
            request.compression.context_window().map(|n| n as usize),
            Some(&request.web.website_policy),
        ),
    )
    .await;
    let effective_query = match expanded {
        Some(expanded) => expanded.text,
        None => request.query.clone(),
    };
    let (effective_query, reports) =
        with_background_reports(effective_query, request.state_scope.as_deref());

    let mut approve = approve;
    let estimate_compaction = until_cancelled(
        cancel,
        history.compact(
            home,
            root,
            &request.prompt,
            &request.compression,
            &primary,
            summarizer.as_ref(),
            CompactionTrigger::Estimate {
                query: &effective_query,
            },
            None,
        ),
    )
    .await;
    if matches!(estimate_compaction, Some(CompactionOutcome::Applied)) {
        if let Some(seed) = &caller_seed {
            if let Some(updated) = history.caller_compaction(seed) {
                *caller_compaction = Some(updated);
            }
        }
    }
    let mut retried = false;
    let mut saw_iteration_limit = false;
    let mut iteration_summary = String::new();
    let mut last_prompt_tokens = 0u64;
    let mut failed;
    let outcome = loop {
        let mut started = false;
        failed = None;
        let result = run_turn_keeping_failure(
            &primary,
            &fallbacks,
            &effective_query,
            options,
            history.clone(),
            |event| {
                match &event {
                    TurnEvent::Text(text) => {
                        started = true;
                        if saw_iteration_limit {
                            iteration_summary.push_str(text);
                        }
                    }
                    TurnEvent::ToolStarted { .. } => {
                        started = true;
                    }
                    TurnEvent::IterationLimit(_) => {
                        saw_iteration_limit = true;
                    }
                    TurnEvent::ContextUsage { prompt_tokens, .. } => {
                        last_prompt_tokens = (*prompt_tokens).max(last_prompt_tokens);
                    }
                    _ => {}
                }
                on_event(event);
            },
            &mut approve,
            &mut failed,
        )
        .await;
        let overflow = matches!(
            result,
            Err(TurnError::Provider(ProviderError::ContextOverflow { .. }))
        );
        if !overflow || started || retried || history.is_compacted() {
            break result;
        }
        retried = true;
        let compaction = until_cancelled(
            cancel,
            history.compact(
                home,
                root,
                &request.prompt,
                &request.compression,
                &primary,
                summarizer.as_ref(),
                CompactionTrigger::Overflow {
                    query: &effective_query,
                },
                None,
            ),
        )
        .await;
        if matches!(compaction, Some(CompactionOutcome::Applied)) {
            if let Some(seed) = &caller_seed {
                if let Some(updated) = history.caller_compaction(seed) {
                    *caller_compaction = Some(updated);
                }
            }
        }
        if !matches!(compaction, None | Some(CompactionOutcome::Applied)) {
            break result;
        }
    };

    match outcome {
        Ok(TurnOutcome::Completed(turn)) => {
            let output = turn.final_response().to_owned();
            let (input_tokens, output_tokens) = turn.usage();
            if let Some(mut w) = writer.take() {
                match block_in_place(|| w.save(&turn, root)) {
                    Ok(saved_id) => *db_session_id = Some(saved_id),
                    Err(err) => {
                        eprintln!("gateway session save failed: {err}");
                        *session_history = turn.into_history();
                        let msg = format!("failed saving session: {err}");
                        return Ok(GatewayTurnResult {
                            status: GatewayTurnStatus::Failed(msg.clone()),
                            iteration_limit: false,
                            output: msg,
                            input_tokens,
                            output_tokens,
                        });
                    }
                }
            }
            *session_history = turn.into_history();
            Ok(GatewayTurnResult {
                status: GatewayTurnStatus::Completed,
                iteration_limit: false,
                output,
                input_tokens,
                output_tokens,
            })
        }
        Ok(TurnOutcome::Interrupted(turn)) => {
            let output = turn.final_response().to_owned();
            let (input_tokens, output_tokens) = turn.usage();
            if let Some(mut w) = writer.take() {
                match block_in_place(|| w.save(&turn, root)) {
                    Ok(saved_id) => *db_session_id = Some(saved_id),
                    Err(err) => {
                        eprintln!("gateway interrupted session save failed: {err}");
                    }
                }
            }
            *session_history = turn.into_history();
            Ok(GatewayTurnResult {
                status: GatewayTurnStatus::Interrupted,
                iteration_limit: false,
                output,
                input_tokens,
                output_tokens,
            })
        }
        Ok(TurnOutcome::IterationLimit(turn)) => {
            let (input_tokens, output_tokens) = turn.usage();
            let final_resp = turn.final_response().to_owned();
            if let Some(mut w) = writer.take() {
                match block_in_place(|| w.save(&turn, root)) {
                    Ok(saved_id) => *db_session_id = Some(saved_id),
                    Err(err) => {
                        eprintln!("gateway iteration-limit session save failed: {err}");
                    }
                }
            }
            *session_history = turn.into_history();
            let output = if !final_resp.trim().is_empty() {
                final_resp
            } else if !iteration_summary.trim().is_empty() {
                iteration_summary
            } else {
                "Iteration limit reached without a final response.".to_owned()
            };
            Ok(GatewayTurnResult {
                status: GatewayTurnStatus::Failed(output.clone()),
                iteration_limit: true,
                output,
                input_tokens: input_tokens.max(last_prompt_tokens),
                output_tokens,
            })
        }
        Err(err) => {
            let mut usage = (0, 0);
            if let Some(turn) = failed.take().filter(|_| err.keeps_turn()) {
                usage = turn.usage();
                if let Some(mut w) = writer.take() {
                    match block_in_place(|| w.save(&turn, root)) {
                        Ok(saved_id) => *db_session_id = Some(saved_id),
                        Err(error) => eprintln!("gateway failed-turn session save failed: {error}"),
                    }
                }
                *session_history = turn.into_history();
            } else {
                if let Some(mut w) = writer.take() {
                    w.forget_turn();
                }
                give_back(reports, request.state_scope.as_deref());
            }
            let msg = match err {
                TurnError::Provider(ProviderError::HttpStatus(code, text)) if text.is_empty() => {
                    format!("provider error: upstream_error {code}")
                }
                TurnError::Provider(ProviderError::HttpStatus(code, text)) => {
                    format!("provider error: upstream_error {code}: {text}")
                }
                TurnError::Provider(ProviderError::ImageInputUnsupported { message }) => {
                    format!("provider error: {message}")
                }
                TurnError::Provider(ProviderError::Upstream { message, .. }) => {
                    format!("provider error: {message}")
                }
                TurnError::InvalidIterationSummary => {
                    "Iteration limit reached: the model did not return a text summary.".into()
                }
                TurnError::InvalidCompletion(reason) => format!("turn failed: {reason}"),
                other => format!("turn failed: {other:?}"),
            };
            Ok(GatewayTurnResult {
                status: GatewayTurnStatus::Failed(msg.clone()),
                iteration_limit: false,
                output: msg,
                input_tokens: usage.0,
                output_tokens: usage.1,
            })
        }
    }
}

pub fn display(event: Event) -> io::Result<()> {
    match event {
        Event::Stdout(text) => {
            let mut output = io::stdout().lock();
            output.write_all(text.as_bytes())?;
            output.flush()
        }
        Event::Stderr(text) => writeln!(io::stderr().lock(), "{text}"),
        Event::Exit(_) | Event::Approval { .. } => Ok(()),
    }
}

pub fn prepare(home: Option<&Path>, mut args: ChatArgs) -> Result<ChatRequest, String> {
    if args.events_json && args.query.is_none() {
        return Err("--events-json requires --query".into());
    }
    let oneshot = args.oneshot || args.events_json;
    let mut startup_warnings = Vec::new();
    if args.continue_last {
        let home = home.ok_or("profile root is unavailable")?;
        // The last session may be one whose turn did not live to be saved.
        hermes_runtime::storage::recover_unfinished_turns(home);
        let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        let store = hermes_runtime::storage::SessionStore::open_read_only(home)
            .map_err(|_| "no saved session to continue".to_owned())?;
        let latest = store
            .recent_in_cwd(1, Some("cli"), Some(&cwd))
            .map_err(|error| error.to_string())?
            .pop()
            .ok_or_else(|| {
                format!(
                    "no saved session to continue in {} (use --resume <id> or `hsr sessions list --all`)",
                    hermes_runtime::paths::normalize_project_dir(&cwd).display()
                )
            })?;
        args.resume = Some(latest.id);
    }
    let mut settings = load_chat_settings(home)?;
    let mut bedrock_region = None;
    let mut bedrock_auth = None;
    let mut bedrock_guardrail = None;
    let (base_url, api_key) = if settings.provider == "vertex" {
        let explicit_key = args
            .api_key
            .clone()
            .or(settings.config_api_key.clone())
            .or(settings.api_key.clone())
            .filter(|v| !v.is_empty());
        let explicit_url = args
            .base_url
            .clone()
            .or_else(|| settings.base_url.clone())
            .filter(|v| !v.is_empty());
        match (explicit_url, explicit_key) {
            (Some(u), Some(k)) => (u, k),
            (u_opt, k_opt) => {
                let (token, v_url) = hermes_runtime::providers::vertex::resolve_vertex_route(
                    &settings.vertex,
                    settings.secrets(),
                )?;
                (u_opt.unwrap_or(v_url), k_opt.unwrap_or(token))
            }
        }
    } else if settings.provider == "bedrock" {
        let region = hermes_runtime::providers::bedrock::resolve_bedrock_region(
            &settings.bedrock,
            settings.secrets(),
        );
        let explicit_key = args
            .api_key
            .clone()
            .or(settings.config_api_key.clone())
            .or(settings.api_key.clone())
            .filter(|v| !v.is_empty());
        let auth = match explicit_key {
            Some(token) => hermes_runtime::providers::bedrock::AwsAuth::Bearer(token),
            None => hermes_runtime::providers::bedrock::resolve_aws_auth(settings.secrets())?,
        };
        let url = args
            .base_url
            .clone()
            .or_else(|| settings.base_url.clone())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| {
                hermes_runtime::providers::bedrock::bedrock_runtime_base_url(&region)
            });
        let key_repr = match &auth {
            hermes_runtime::providers::bedrock::AwsAuth::Bearer(t) => t.clone(),
            hermes_runtime::providers::bedrock::AwsAuth::SigV4 { .. } => "aws-sigv4".to_owned(),
        };
        bedrock_region = Some(region);
        bedrock_auth = Some(auth);
        bedrock_guardrail = settings.bedrock.guardrail_config();
        (url, key_repr)
    } else if hermes_runtime::providers::oauth::resolve_oauth_provider(settings.provider).is_some()
    {
        let explicit_key = args
            .api_key
            .clone()
            .or(settings.config_api_key.clone())
            .or(settings.api_key.clone())
            .filter(|v| !v.is_empty());
        let explicit_url = args.base_url.clone().filter(|v| !v.is_empty());
        match explicit_key {
            Some(k) => {
                let u = explicit_url
                    .or_else(|| settings.base_url.clone())
                    .filter(|v| !v.is_empty())
                    .ok_or(format!("model base URL is required. {SETUP_HINT}"))?;
                (u, k)
            }
            None => {
                let resolved = hermes_runtime::providers::oauth::resolve_oauth_credentials(
                    home,
                    settings.provider,
                    settings.secrets(),
                )?;
                let u = explicit_url.unwrap_or(resolved.base_url);
                (u, resolved.access_token)
            }
        }
    } else {
        let base_url = args
            .base_url
            .or_else(|| settings.base_url.clone())
            .filter(|value| !value.is_empty())
            .ok_or(format!("model base URL is required. {SETUP_HINT}"))?;
        let vendor_api_key = settings.vendor_key_for(settings.provider, &base_url);
        let api_key = args
            .api_key
            .or(settings.config_api_key.clone())
            .or(settings.api_key.clone())
            .or(vendor_api_key)
            .filter(|value| !value.is_empty())
            // A custom endpoint may be a local server that wants no key; the reference sends this
            // placeholder there, and the endpoint's own 401 is the answer if it does want one.
            .or_else(|| {
                hermes_runtime::config::ChatSettings::keyless_endpoint(settings.provider)
                    .then(|| "no-key-required".to_owned())
            })
            .ok_or(format!("API key is required. {SETUP_HINT}"))?;
        (base_url, api_key)
    };
    if let Some(model) = args.model.as_deref().or(settings.model.as_deref()) {
        // The reference's order after `model.context_length`: an explicit `model_overrides`
        // entry, then the matching `providers` entry, then a `_default` override.
        let overrides = &settings.model_overrides;
        let window = overrides
            .explicit_window(settings.provider, model)
            .or_else(|| {
                hermes_runtime::config::custom_context_length(
                    &settings.custom_providers,
                    &base_url,
                    model,
                )
            })
            .or_else(|| overrides.default_window(settings.provider));
        if let Some(window) = window {
            settings.compression.set_context_length_if_unset(window);
        }
    }
    if let Some(model) = args.model.as_deref().or(settings.model.as_deref()) {
        settings.compression.set_route(model, settings.provider);
    }
    settings.terminal_env.scratch = home.and_then(hermes_runtime::scratch::directory);
    hermes_runtime::redact::set_enabled(settings.redact_secrets);
    if !settings.redact_secrets {
        let message = "secret redaction is off (security.redact_secrets or HERMES_REDACT_SECRETS); credentials in tool output reach the model unmasked.";
        if args.events_json {
            startup_warnings.push(message.to_owned());
        } else {
            eprintln!("Warning: {message}");
        }
    }
    let mut extras = hermes_runtime::providers::Extras::default();
    // A named provider's own request fields (what its hooks add with no reasoning setting).
    if let Some(profile) = hermes_runtime::providers::profiles::lookup(settings.provider) {
        extras.body = profile.default_body();
    }
    if let Some(model) = args.model.as_deref().or(settings.model.as_deref()) {
        if settings.provider == "custom" || settings.named_custom {
            // The reference's `custom` profile asks for `reasoning_effort` (medium unless
            // `agent.reasoning_effort` or `agent.reasoning_overrides` say otherwise) on
            // chat completions; the endpoint's own `extra_body` wins over it.
            if !settings.responses {
                extras
                    .body
                    .extend(settings.reasoning.custom_fields(model, &base_url));
            }
            for message in hermes_runtime::config::custom_endpoint_warnings(
                &settings.misplaced_keys,
                &settings.custom_providers,
                &base_url,
                model,
            ) {
                if args.events_json {
                    startup_warnings.push(message);
                } else {
                    eprintln!("Warning: {message}");
                }
            }
            let mut body = extras.body;
            if let Some(own) = hermes_runtime::config::custom_extra_body(
                &settings.custom_providers,
                &base_url,
                model,
            ) {
                hermes_runtime::providers::merge_body_maps(&mut body, &own);
            }
            extras.body = body;
        }
    }
    // `model.default_headers` first; the endpoint's own `extra_headers` win over them.
    extras.headers = settings.default_headers.clone();
    for (name, value) in
        hermes_runtime::config::custom_extra_headers(&settings.custom_providers, &base_url)
    {
        extras
            .headers
            .retain(|(known, _)| !known.eq_ignore_ascii_case(&name));
        extras.headers.push((name, value));
    }
    let summary = summary_route(&settings, &base_url, &api_key)?;
    let delegate = side_route(
        &settings,
        &settings.delegation_route,
        "delegation",
        &base_url,
        &api_key,
        true,
    )?;
    let prefill = match settings.prefill_file.as_deref() {
        Some(path) => {
            let (messages, warning) = hermes_runtime::config::load_prefill(path, home);
            if let Some(warning) = warning {
                if args.events_json {
                    startup_warnings.push(warning);
                } else {
                    eprintln!("Warning: {warning}");
                }
            }
            messages
        }
        None => Vec::new(),
    };
    Ok(ChatRequest {
        user_images: Vec::new(),
        events_json: args.events_json,
        ui_mode: args.ui.map(UiModeSetting::from).unwrap_or(settings.ui_mode),
        resume_display: settings.resume_display.clone(),
        terminal_osc: settings.terminal_osc,
        startup_warnings,
        state_scope: None,
        user_queue: None,
        session_source: None,
        detailed_events: false,
        prefill,
        summary,
        delegate,
        vision_route: side_route(
            &settings,
            &settings.vision_route,
            "auxiliary.vision",
            &base_url,
            &api_key,
            false,
        )?,
        root: std::env::current_dir()
            .map_err(|error| error.to_string())?
            .into_os_string(),
        single_query: args.query.is_some(),
        query: args.query.unwrap_or_default(),
        resume: args.resume,
        save_session: args.save_session,
        max_turns: args.max_turns.unwrap_or(settings.max_turns),
        attempts: settings.api_max_attempts,
        prompt: settings.prompt,
        compression: settings.compression,
        keep_phone_numbers: settings.keep_phone_numbers,
        stall_guards: settings.stall_guards,
        intent_ack_continuation: settings.intent_ack_continuation,
        debug_log: args.debug_log.clone(),
        delegation: settings.delegation.clone(),
        oneshot,
        approvals: {
            let mut approvals = settings.approvals.clone();
            approvals.approve_all |= args.yolo;
            approvals
        },
        approval_policy: None,
        approval_timeout_secs: ((!oneshot && crate::approval::available())
            || settings.approvals.answers_without_a_person()
            || args.yolo)
            .then_some(settings.approval_timeout_secs),
        terminal_approval_timeout_secs: Some(settings.approval_timeout_secs),
        terminal_local: settings.terminal_local,
        terminal_env: settings.terminal_env,
        clarify_timeout_secs: settings.clarify_timeout_secs,
        mcp_servers: settings.mcp_servers,
        mcp_result_size_chars: settings.mcp_result_size_chars,
        primary: Route {
            model: settings.model,
            provider: settings.provider.into(),
            responses: settings.responses,
            extras,
            reasoning: settings.reasoning.clone(),
            timeout_secs: settings.model_timeout_secs,
            openai_native_web_search: settings.web.search
                == hermes_runtime::web_tools::Backend::OpenaiNative,
            base_url,
            api_key,
            bedrock_region,
            bedrock_auth,
            bedrock_guardrail,
            streaming: settings.streaming,
            prompt_cache_ttl: settings.prompt_cache_ttl,
        },
        fallbacks: settings
            .fallbacks
            .into_iter()
            .map(|config| Route {
                model: Some(config.model),
                provider: config.provider.into(),
                responses: config.responses,
                base_url: config.base_url,
                api_key: config.api_key.unwrap_or_default(),
                extras: Default::default(),
                reasoning: settings.reasoning.clone(),
                timeout_secs: config.timeout_secs.or(settings.model_timeout_secs),
                openai_native_web_search: settings.web.search
                    == hermes_runtime::web_tools::Backend::OpenaiNative,
                bedrock_region: None,
                bedrock_auth: None,
                bedrock_guardrail: None,
                streaming: settings.streaming,
                prompt_cache_ttl: settings.prompt_cache_ttl,
            })
            .collect(),
        web: settings.web,
        browser: settings.browser,
        memory: settings.memory,
        vision: settings.vision,
        image_gen: settings.image_gen,
        tts: settings.tts,
        stt: settings.stt,
        x_search: settings.x_search,
        tools: settings.tools,
        image_input_mode_text: settings.image_input_mode_text,
        model_override: args.model,
    })
}

pub async fn execute<A, F>(
    home: Option<&Path>,
    request: ChatRequest,
    emit: impl FnMut(Event) -> bool,
    approve: A,
) -> Result<u8, String>
where
    A: FnMut(ApprovalRequest) -> F + Send,
    F: Future<Output = ApprovalDecision> + Send + 'static,
{
    execute_with_context(home, request, None, None, emit, approve).await
}

#[allow(dead_code)]
pub async fn execute_with_guard<A, F>(
    home: Option<&Path>,
    request: ChatRequest,
    guard: Option<&std::sync::Mutex<CompactionGuard>>,
    emit: impl FnMut(Event) -> bool,
    approve: A,
) -> Result<u8, String>
where
    A: FnMut(ApprovalRequest) -> F + Send,
    F: Future<Output = ApprovalDecision> + Send + 'static,
{
    execute_with_context(home, request, guard, None, emit, approve).await
}

pub async fn execute_with_context<A, F>(
    home: Option<&Path>,
    request: ChatRequest,
    guard: Option<&std::sync::Mutex<CompactionGuard>>,
    mcp_pool: Option<&McpPool>,
    emit: impl FnMut(Event) -> bool,
    approve: A,
) -> Result<u8, String>
where
    A: FnMut(ApprovalRequest) -> F + Send,
    F: Future<Output = ApprovalDecision> + Send + 'static,
{
    execute_with_cancel(home, request, guard, mcp_pool, None, emit, approve).await
}

pub async fn execute_with_cancel<A, F>(
    home: Option<&Path>,
    mut request: ChatRequest,
    guard: Option<&std::sync::Mutex<CompactionGuard>>,
    mcp_pool: Option<&McpPool>,
    cancel_flag: Option<&std::sync::atomic::AtomicBool>,
    mut emit: impl FnMut(Event) -> bool,
    approve: A,
) -> Result<u8, String>
where
    A: FnMut(ApprovalRequest) -> F + Send,
    F: Future<Output = ApprovalDecision> + Send + 'static,
{
    let root = Path::new(&request.root);
    if !root.is_absolute()
        || request.max_turns == 0
        || (request.save_session && request.resume.is_some())
    {
        return Err("invalid chat request".into());
    }
    let mut writer = if let Some(id) = request.resume.as_deref() {
        let home = home.ok_or("profile root is unavailable")?;
        Some(
            block_in_place(|| SessionWriter::prepare_resume(home, id))
                .map_err(|error| error.to_string())?,
        )
    } else if request.save_session {
        let home = home.ok_or("profile root is unavailable")?;
        Some(block_in_place(|| SessionWriter::prepare(home)).map_err(|error| error.to_string())?)
    } else {
        None
    };
    let model = request
        .model_override
        .or_else(|| {
            writer
                .as_ref()
                .and_then(SessionWriter::saved_model)
                .map(str::to_owned)
        })
        .or_else(|| request.primary.model.clone())
        .filter(|value| !value.is_empty())
        .ok_or("model name is required")?;
    // Only now is the model known: a resumed session may have another one than the config.
    request.compression.infer_context_length(&model);
    let mut history = writer
        .as_mut()
        .map_or_else(Default::default, SessionWriter::take_history);
    if let Some(writer) = writer.as_mut() {
        if let Some(warning) = home.and_then(|home| block_in_place(|| backup_sessions_if_due(home)))
        {
            if request.events_json {
                emit(Event::Stdout(json_warning(&warning)));
            } else {
                emit(Event::Stderr(format!("Warning: {warning}")));
            }
        }
        writer.track_turn(&history, root);
    }
    let cache_scope = writer
        .as_ref()
        .and_then(SessionWriter::session_id)
        .or(request.state_scope.as_deref());
    let primary =
        request
            .primary
            .open_with_session(model.clone(), request.attempts, cache_scope)?;
    let summarizer = match &request.summary {
        Some(route) => Some(route.open(route.model.clone().unwrap_or(model), request.attempts)?),
        None => None,
    };
    let json_mode = request.events_json;
    for warning in &request.startup_warnings {
        if json_mode {
            emit(Event::Stdout(json_warning(warning)));
        }
    }
    let (mcp, warnings, shared_mcp) = if let Some(pool) = mcp_pool {
        match hermes_runtime::turn::until_cancelled(
            cancel_flag,
            pool.acquire(
                &request.mcp_servers,
                home.map(Path::to_path_buf),
                request.mcp_result_size_chars,
            ),
        )
        .await
        {
            Some((clients, warnings)) => (Some(clients), warnings, true),
            None => (None, Vec::new(), true),
        }
    } else {
        match hermes_runtime::turn::until_cancelled(
            cancel_flag,
            McpClients::start_with_options(
                &request.mcp_servers,
                home.map(Path::to_path_buf),
                request.mcp_result_size_chars,
            ),
        )
        .await
        {
            Some((clients, warnings)) => (Some(std::sync::Arc::new(clients)), warnings, false),
            None => (None, Vec::new(), false),
        }
    };
    for warning in warnings {
        if json_mode {
            emit(Event::Stdout(json_warning(&warning)));
        } else {
            emit(Event::Stderr(warning));
        }
    }
    let journal = match &request.debug_log {
        Some(path) => Some(hermes_runtime::journal::Journal::open(Path::new(path))?),
        None => None,
    };
    let delegate_route = match &request.delegate {
        Some(route) => Some(route.open(
            route.model.clone().unwrap_or_else(|| primary.model.clone()),
            request.attempts,
        )?),
        None => None,
    };
    let vision_route = match &request.vision_route {
        Some(route) => Some(route.open(
            route.model.clone().unwrap_or_else(|| primary.model.clone()),
            request.attempts,
        )?),
        None => None,
    };
    let delegation =
        hermes_runtime::delegation::Delegation::new(request.delegation.clone(), request.oneshot)
            .with_route(delegate_route);
    // Only a conversation in a program that goes on can take results after the turn.
    let conversation = request
        .state_scope
        .clone()
        .or_else(|| writer.as_ref()?.session_id().map(str::to_owned));
    let delegation = match conversation.as_deref() {
        Some(scope) if shared_mcp && !request.oneshot && !request.single_query => {
            delegation.in_conversation(scope, mcp.clone(), request.approval_policy.clone())
        }
        _ => delegation,
    };
    let options = TurnOptions {
        single_query: request.single_query,
        journal: journal.as_ref(),
        delegation: Some(&delegation),
        system_prompt_override: None,
        ephemeral_system_prompt: request.prompt.ephemeral_system_prompt.as_deref(),
        child: None,
        delegate_depth: 0,
        cancel_flag,
        steer_queue: None,
        user_queue: request.user_queue.as_deref(),
        prefill: (!request.prefill.is_empty()).then_some(request.prefill.as_slice()),
        state_scope: request.state_scope.as_deref(),
        approval_policy: request.approval_policy.as_deref(),
        image_input_mode_text: request.image_input_mode_text,
        user_images: &[],
        mcp: mcp.as_deref(),
        web: Some(&request.web),
        browser: Some(&request.browser),
        memory: Some(&request.memory),
        vision: Some(&request.vision),
        vision_route: vision_route.as_ref(),
        image_gen: Some(&request.image_gen),
        tts: Some(&request.tts),
        stt: Some(&request.stt),
        x_search: Some(&request.x_search),
        tools: &request.tools,
        root,
        profile: home,
        session_id: writer.as_ref().and_then(SessionWriter::session_id),
        max_turns: request.max_turns,
        approval_timeout_secs: request.approval_timeout_secs,
        terminal_approval_timeout_secs: request.terminal_approval_timeout_secs,
        terminal_local: request.terminal_local,
        compression: Some(&request.compression),
        keep_phone_numbers: request.keep_phone_numbers,
        stall_guards: request.stall_guards,
        intent_ack_continuation: &request.intent_ack_continuation,
        summarizer: summarizer.as_ref(),
        compaction_guard: guard,
        unfinished: writer.as_ref().and_then(SessionWriter::unfinished),
        terminal_env: Some(&request.terminal_env),
        clarify_timeout_secs: request.clarify_timeout_secs,
    };
    block_in_place(|| history.capture_prompt(&options, &request.prompt, &primary));
    let fallbacks = request
        .fallbacks
        .iter()
        .filter_map(|route| {
            route
                .open_with_session(route.model.clone()?, request.attempts, cache_scope)
                .ok()
        })
        .collect::<Vec<_>>();
    let prepared_query = if request.oneshot {
        let pasted =
            crate::ui::pasted_media::extract_standalone_data_image(&request.query, home, root);
        for warning in &pasted.warnings {
            if json_mode {
                emit(Event::Stdout(json_warning(warning)));
            } else {
                emit(Event::Stderr(format!("Warning: {warning}")));
            }
        }
        if !pasted.images.is_empty() && !json_mode {
            emit(Event::Stderr(format!(
                "Attached pasted image(s): {}",
                pasted
                    .images
                    .iter()
                    .map(|i| i.display_name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
        crate::ui::pasted_media::format_prompt_with_pasted_images(
            &pasted.remaining_text,
            &pasted.images,
        )
    } else {
        request.query.clone()
    };
    let effective_query = match hermes_runtime::turn::until_cancelled(
        cancel_flag,
        hermes_runtime::context_refs::expand_context_references(
            &prepared_query,
            root,
            request.compression.context_window().map(|n| n as usize),
            Some(&request.web.website_policy),
        ),
    )
    .await
    {
        Some(expanded) => {
            for warning in &expanded.warnings {
                if json_mode {
                    emit(Event::Stdout(json_warning(warning)));
                } else {
                    emit(Event::Stderr(format!("Warning: {warning}")));
                }
            }
            if !expanded.expanded.is_empty() && !json_mode {
                emit(Event::Stderr(format!(
                    "Attached context: {}",
                    expanded.expanded.join(", ")
                )));
            }
            expanded.text
        }
        None => request.query.clone(),
    };
    let (effective_query, reports) =
        with_background_reports(effective_query, conversation.as_deref());

    let mut receiving = true;
    let mut failed = None;
    let outcome = {
        let turn = async {
            let mut approve = approve;
            let mut compaction = hermes_runtime::turn::until_cancelled(
                cancel_flag,
                history.compact(
                    home,
                    root,
                    &request.prompt,
                    &request.compression,
                    &primary,
                    summarizer.as_ref(),
                    CompactionTrigger::Estimate {
                        query: &effective_query,
                    },
                    guard,
                ),
            )
            .await
            .unwrap_or(CompactionOutcome::Unchanged);
            let mut retried = false;
            loop {
                if let CompactionOutcome::Skipped = compaction {
                    receiving = emit(if json_mode {
                        let mut fields = serde_json::Map::new();
                        fields.insert("reason".into(), serde_json::json!("skipped"));
                        Event::Stdout(json_event("context_compressed", fields))
                    } else {
                        Event::Stderr(
                            "Context compression skipped: no usable shorter context.".into(),
                        )
                    });
                }
                // Output or tool effects from a failed attempt cannot be replayed safely.
                let mut started = false;
                let detailed = request.state_scope.is_some() || request.detailed_events;
                failed = None;
                let result = run_turn_keeping_failure(
                    &primary,
                    &fallbacks,
                    &effective_query,
                    options,
                    history.clone(),
                    |event| {
                        started |=
                            matches!(event, TurnEvent::Text(_) | TurnEvent::ToolStarted { .. });
                        if matches!(
                            event,
                            TurnEvent::ContextUsage { .. }
                                | TurnEvent::Reasoning(_)
                                | TurnEvent::ToolCallProgress { .. }
                                | TurnEvent::ToolOutput { .. }
                                | TurnEvent::ToolMedia { .. }
                        ) && (json_mode || !detailed)
                        {
                            return;
                        }
                        if receiving {
                            receiving = emit(if json_mode {
                                format_json_event(event)
                            } else {
                                format_event(event, detailed)
                            });
                        }
                    },
                    &mut approve,
                    &mut failed,
                )
                .await;
                let overflow = matches!(
                    result,
                    Err(TurnError::Provider(ProviderError::ContextOverflow { .. }))
                );
                if !overflow || started || retried || history.is_compacted() {
                    break result;
                }
                retried = true;
                compaction = history
                    .compact(
                        home,
                        root,
                        &request.prompt,
                        &request.compression,
                        &primary,
                        summarizer.as_ref(),
                        CompactionTrigger::Overflow {
                            query: &request.query,
                        },
                        guard,
                    )
                    .await;
                if !matches!(compaction, CompactionOutcome::Applied) {
                    break result;
                }
                receiving = emit(if json_mode {
                    let mut fields = serde_json::Map::new();
                    fields.insert("reason".into(), serde_json::json!("overflow"));
                    Event::Stdout(json_event("context_compressed", fields))
                } else {
                    Event::Stderr(
                        "Context window exceeded: retrying with compressed history.".into(),
                    )
                });
            }
        };
        let period = Duration::from_secs(60);
        let mut refresh = interval_at(Instant::now() + period, period);
        tokio::pin!(turn);
        loop {
            tokio::select! {
                result = &mut turn => break result,
                _ = refresh.tick(), if request.resume.is_some() => {
                    if let Some(writer) = &writer {
                        block_in_place(|| writer.refresh()).map_err(|error| error.to_string())?;
                    }
                }
            }
        }
    };
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(error) => {
            // A resumed session keeps its own model, which may not be the configured one.
            let asked = failed
                .as_ref()
                .map(|turn| format!(" for model {:?}", turn.model()))
                .unwrap_or_default();
            // The steps before the error have been paid for and may have changed files.
            if let Some(mut writer) = writer {
                match failed.filter(|_| error.keeps_turn()) {
                    Some(turn) => match block_in_place(|| writer.save(&turn, root)) {
                        Ok(id) if json_mode => {
                            let mut fields = serde_json::Map::new();
                            fields.insert("id".into(), serde_json::json!(id));
                            emit(Event::Stdout(json_event("session", fields)));
                        }
                        Ok(id) => {
                            emit(Event::Stderr(format!("Session: {id}")));
                        }
                        Err(error) => {
                            emit(Event::Stderr(format!(
                                "Could not save the session: {error}"
                            )));
                        }
                    },
                    None => {
                        writer.forget_turn();
                        give_back(reports, conversation.as_deref());
                    }
                }
            }
            return Err(match error {
                    hermes_runtime::turn::TurnError::InvalidIterationSummary => {
                        "Iteration limit reached: the model did not return a text summary (it tried to call another tool or returned empty output). Send a follow-up message or raise agent.max_turns.".into()
                    }
                    TurnError::Provider(ProviderError::ImageInputUnsupported { message }) => {
                    format!("provider error: {message}")
                }
                TurnError::Provider(ProviderError::Upstream { message, .. }) => {
                        format!("provider error: {message}")
                    }
                    TurnError::InvalidCompletion(reason) => format!("turn failed: {reason}"),
                    TurnError::Provider(ProviderError::HttpStatus(code, text)) if text.is_empty() => {
                        format!("turn failed: the model server answered HTTP {code}{asked}")
                    }
                    TurnError::Provider(ProviderError::HttpStatus(code, text)) => {
                        format!("turn failed: the model server answered HTTP {code}{asked}: {text}")
                    }
                    other => format!("turn failed: {other:?}"),
            });
        }
    };
    if !receiving || (!json_mode && !emit(Event::Stdout("\n".into()))) {
        if !shared_mcp {
            if let Some(mcp) = mcp {
                mcp.shutdown().await;
            }
        }
        return Err("chat output was interrupted".into());
    }
    match outcome {
        TurnOutcome::Completed(turn) => {
            let saved_id = if let Some(mut writer) = writer {
                Some(
                    block_in_place(|| writer.save(&turn, root))
                        .map_err(|error| error.to_string())?,
                )
            } else {
                None
            };
            let (input, output) = turn.usage();
            if json_mode {
                let mut fields = serde_json::Map::new();
                fields.insert("input_tokens".into(), serde_json::json!(input));
                fields.insert("output_tokens".into(), serde_json::json!(output));
                let cached = turn.cached_tokens();
                fields.insert("cached_tokens".into(), serde_json::json!(cached));
                emit(Event::Stdout(json_event("usage", fields)));
            } else if request.state_scope.is_some() {
                emit(Event::Stderr(format!("Usage: {input} {output}")));
            }
            if let Some(id) = saved_id {
                if json_mode {
                    let mut fields = serde_json::Map::new();
                    fields.insert("id".into(), serde_json::json!(id));
                    emit(Event::Stdout(json_event("session", fields)));
                } else {
                    emit(Event::Stderr(format!("Session: {id}")));
                }
            }
            if !shared_mcp {
                if let Some(mcp) = mcp {
                    mcp.shutdown().await;
                }
            }
            if json_mode {
                emit(Event::Stdout(json_done(0, "completed")));
            }
            Ok(0)
        }
        TurnOutcome::Interrupted(turn) => {
            if cancel_flag.is_some() {
                let saved_id = if let Some(mut writer) = writer {
                    match block_in_place(|| writer.save(&turn, root)) {
                        Ok(id) => Some(id),
                        Err(error) => {
                            emit(Event::Stderr(format!(
                                "Could not save the session: {error}"
                            )));
                            None
                        }
                    }
                } else {
                    None
                };
                let (input, output) = turn.usage();
                if json_mode {
                    let mut fields = serde_json::Map::new();
                    fields.insert("input_tokens".into(), serde_json::json!(input));
                    fields.insert("output_tokens".into(), serde_json::json!(output));
                    let cached = turn.cached_tokens();
                    fields.insert("cached_tokens".into(), serde_json::json!(cached));
                    emit(Event::Stdout(json_event("usage", fields)));
                } else if request.state_scope.is_some() {
                    emit(Event::Stderr(format!("Usage: {input} {output}")));
                }
                if let Some(id) = saved_id {
                    if json_mode {
                        let mut fields = serde_json::Map::new();
                        fields.insert("id".into(), serde_json::json!(id));
                        emit(Event::Stdout(json_event("session", fields)));
                    } else {
                        emit(Event::Stderr(format!("Session: {id}")));
                    }
                }
            }
            if !shared_mcp {
                if let Some(mcp) = mcp {
                    mcp.shutdown().await;
                }
            }
            if json_mode {
                emit(Event::Stdout(json_done(130, "interrupted")));
            }
            Ok(130)
        }
        TurnOutcome::IterationLimit(turn) => {
            // H4: persist partial turn history and emit token usage even when hitting max_turns.
            let saved_id = if let Some(mut writer) = writer {
                match block_in_place(|| writer.save(&turn, root)) {
                    Ok(id) => Some(id),
                    Err(error) => {
                        emit(Event::Stderr(format!(
                            "Could not save the session: {error}"
                        )));
                        None
                    }
                }
            } else {
                None
            };
            let (input, output) = turn.usage();
            if json_mode {
                let mut fields = serde_json::Map::new();
                fields.insert("input_tokens".into(), serde_json::json!(input));
                fields.insert("output_tokens".into(), serde_json::json!(output));
                let cached = turn.cached_tokens();
                fields.insert("cached_tokens".into(), serde_json::json!(cached));
                emit(Event::Stdout(json_event("usage", fields)));
            } else if request.state_scope.is_some() {
                emit(Event::Stderr(format!("Usage: {input} {output}")));
            }
            if let Some(id) = saved_id {
                if json_mode {
                    let mut fields = serde_json::Map::new();
                    fields.insert("id".into(), serde_json::json!(id));
                    emit(Event::Stdout(json_event("session", fields)));
                } else {
                    emit(Event::Stderr(format!("Session: {id}")));
                }
            }
            if !shared_mcp {
                if let Some(mcp) = mcp {
                    mcp.shutdown().await;
                }
            }
            if json_mode {
                emit(Event::Stdout(json_done(1, "iteration_limit")));
            }
            Ok(1)
        }
    }
}

fn format_json_event(event: TurnEvent<'_>) -> Event {
    let mut fields = serde_json::Map::new();
    let line = match event {
        TurnEvent::Text(text) => {
            fields.insert("text".into(), serde_json::json!(text));
            json_event("text", fields)
        }
        TurnEvent::Reasoning(_)
        | TurnEvent::ToolCallProgress { .. }
        | TurnEvent::ToolOutput { .. }
        | TurnEvent::ToolMedia { .. } => String::new(),
        TurnEvent::Fallback { model, reason } => {
            fields.insert("model".into(), serde_json::json!(model));
            if !reason.is_empty() {
                fields.insert("reason".into(), serde_json::json!(reason));
            }
            json_event("fallback", fields)
        }
        TurnEvent::ImagesOmitted {
            model,
            permanent,
            reason,
        } => {
            fields.insert("model".into(), serde_json::json!(model));
            fields.insert("permanent".into(), serde_json::json!(permanent));
            if !reason.is_empty() {
                fields.insert("reason".into(), serde_json::json!(reason));
            }
            json_event("images_omitted", fields)
        }
        TurnEvent::ToolStarted { name, .. } => {
            fields.insert("name".into(), serde_json::json!(name));
            json_event("tool_started", fields)
        }
        TurnEvent::ToolFinished {
            name, succeeded, ..
        } => {
            fields.insert("name".into(), serde_json::json!(name));
            fields.insert("succeeded".into(), serde_json::json!(succeeded));
            json_event("tool_finished", fields)
        }
        TurnEvent::IterationLimit(limit) => {
            fields.insert("limit".into(), serde_json::json!(limit));
            json_event("iteration_limit", fields)
        }
        TurnEvent::UserMessage(text) => {
            fields.insert("text".into(), serde_json::json!(text));
            json_event("user_message", fields)
        }
        TurnEvent::OutputTruncated => {
            fields.insert("reason".into(), serde_json::json!("length"));
            json_event("output_truncated", fields)
        }
        TurnEvent::ContextSqueezed => {
            fields.insert("reason".into(), serde_json::json!("midturn"));
            json_event("context_compressed", fields)
        }
        TurnEvent::ContextUsage { .. } => String::new(),
    };
    Event::Stdout(line)
}

fn format_event(event: TurnEvent<'_>, detailed: bool) -> Event {
    match event {
        TurnEvent::Text(text) => Event::Stdout(text.into()),
        TurnEvent::Reasoning(text) => Event::Stderr(format!(
            "Reasoning: {}",
            serde_json::to_string(text).unwrap_or_else(|_| "\"\"".into())
        )),
        TurnEvent::ToolCallProgress { name, args_bytes } => {
            Event::Stderr(format!("Preparing tool: {name:?}\t{args_bytes}"))
        }
        TurnEvent::Fallback { model, reason } => {
            if reason.is_empty() {
                Event::Stderr(format!("Model fallback: {model:?}"))
            } else {
                Event::Stderr(format!("Model fallback: {model:?} ({reason})"))
            }
        }
        TurnEvent::ImagesOmitted {
            model,
            permanent,
            reason,
        } => {
            if permanent {
                Event::Stderr(format!(
                    "Warning: omitted image(s) for {model} ({reason}); images are disabled for this model in this session."
                ))
            } else {
                Event::Stderr(format!(
                    "Warning: omitted image(s) for this request to {model} ({reason}); future images will still be sent."
                ))
            }
        }
        TurnEvent::ToolStarted { name, detail, .. } => match detail.filter(|_| detailed) {
            Some(detail) => Event::Stderr(format!("Tool started: {name:?}\t{detail}")),
            None => Event::Stderr(format!("Tool started: {name:?}")),
        },
        TurnEvent::ToolOutput { name, text } => Event::Stderr(format!(
            "Tool output: {name:?}\t{}",
            serde_json::to_string(text).unwrap_or_else(|_| "\"\"".into())
        )),
        TurnEvent::ToolMedia { name, path } => Event::Stderr(format!(
            "Tool media: {name:?}\t{}",
            serde_json::to_string(path).unwrap_or_else(|_| "\"\"".into())
        )),
        TurnEvent::ToolFinished {
            name,
            succeeded,
            summary,
            ..
        } => {
            let status = if succeeded { "completed" } else { "failed" };
            match summary.filter(|_| detailed) {
                Some(summary) => Event::Stderr(format!("Tool {status}: {name:?}\t{summary}")),
                None => Event::Stderr(format!("Tool {status}: {name:?}")),
            }
        }
        TurnEvent::IterationLimit(limit) => Event::Stderr(format!(
            "Iteration limit reached ({limit}). Requesting summary."
        )),
        TurnEvent::UserMessage(text) => {
            Event::Stderr(format!("User message: {}", serde_json::json!(text)))
        }
        TurnEvent::OutputTruncated => Event::Stderr(
            "Response truncated: model reached its max_tokens output limit. Send \"continue\" or raise max_tokens."
                .into(),
        ),
        TurnEvent::ContextSqueezed => Event::Stderr(
            "Context window exceeded: replacing earlier steps of this turn with a summary and retrying."
                .into(),
        ),
        TurnEvent::ContextUsage {
            prompt_tokens,
            estimated,
        } => Event::Stderr(format!(
            "Context: {prompt_tokens} {}",
            if estimated { "est" } else { "exact" }
        )),
    }
}

/// Run one unattended turn and return the final text and the exit status. Nothing is asked of
/// a person: file writes and commands are not offered, and the turn is not saved as a session.
/// `activity` is called on every output event so that a caller can watch for a stalled turn.
pub async fn run_text(
    home: Option<&Path>,
    query: String,
    model: Option<String>,
    platform: &str,
    workdir: Option<&Path>,
    mut activity: impl FnMut(),
) -> Result<(String, u8), String> {
    let env = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
    let args = ChatArgs {
        query: Some(query),
        oneshot: true,
        save_session: false,
        resume: None,
        continue_last: false,
        max_turns: None,
        base_url: env("HERMES_BASE_URL"),
        model: model.or_else(|| env("HERMES_MODEL")),
        api_key: env("HERMES_API_KEY"),
        yolo: false,
        debug_log: None,
        events_json: false,
        ui: None,
    };
    let mut request = prepare(home, args)?;
    if let Some(dir) = workdir.filter(|dir| dir.is_absolute() && dir.is_dir()) {
        request.root = dir.as_os_str().to_os_string();
    }
    request.tools = hermes_runtime::config::load_tool_policy(home, platform)?;
    if platform == "cron" {
        // Loop prevention: cron runs cannot schedule other cron jobs unless explicitly opted in.
        let allow_scheduling = home.is_some_and(hermes_runtime::cron::allow_agent_scheduling);
        if !allow_scheduling {
            request.tools = request.tools.without_tools(&["cronjob_manage"]);
        }
        // No person answers a cron job: unflagged commands run, flagged ones follow `cron_mode`.
        let policy =
            hermes_runtime::approval_policy::ApprovalPolicy::new(request.approvals().clone());
        policy.set_unattended(request.approvals().cron_approves);
        request.approval_policy = Some(std::sync::Arc::new(policy));
    }
    let mut text = String::new();
    let code = execute(
        home,
        request,
        |event| {
            activity();
            if let Event::Stdout(chunk) = event {
                text.push_str(&chunk);
            }
            true
        },
        |_| async { ApprovalDecision::Unavailable },
    )
    .await?;
    Ok((text, code))
}

impl ChatRequest {
    pub fn is_interactive(&self) -> bool {
        self.query.is_empty()
    }

    /// A single query that no person can answer: `--oneshot`, or no terminal to ask on.
    pub fn is_unattended(&self, terminal_available: bool) -> bool {
        !self.is_interactive() && (self.oneshot || !terminal_available)
    }

    /// The model the next turn uses: the `/model` choice, else the configured default.
    pub fn model(&self) -> Option<&str> {
        self.model_override
            .as_deref()
            .or(self.primary.model.as_deref())
    }

    pub fn set_model(&mut self, model: &str) {
        self.model_override = Some(model.to_owned());
    }

    pub fn resume(&self) -> Option<&str> {
        self.resume.as_deref()
    }

    /// The request for one turn of an interactive conversation: the first turn saves a new
    /// session, later ones continue it.
    pub fn for_turn(mut self, query: &str, scope: &str, session: Option<&str>) -> Self {
        self.query = query.to_owned();
        self.single_query = false;
        self.state_scope = Some(scope.to_owned());
        self.resume = session.map(str::to_owned);
        self.save_session = session.is_none();
        self
    }

    pub fn with_user_queue(mut self, queue: UserQueue) -> Self {
        self.user_queue = Some(queue);
        self
    }

    pub fn approvals(&self) -> &hermes_runtime::approval_policy::ApprovalSettings {
        &self.approvals
    }

    pub fn ui_mode(&self) -> UiModeSetting {
        self.ui_mode
    }

    pub fn resume_display(&self) -> &ResumeDisplaySettings {
        &self.resume_display
    }

    pub fn terminal_osc(&self) -> TerminalOscSettings {
        self.terminal_osc
    }

    pub fn has_explicit_model_override(&self) -> bool {
        self.model_override.is_some()
    }

    pub fn set_primary_model(&mut self, model: Option<String>) {
        self.primary.model = model;
    }

    pub fn primary_model(&self) -> Option<&str> {
        self.primary.model.as_deref()
    }

    pub fn provider_name(&self) -> &str {
        &self.primary.provider
    }

    pub fn context_length(&self) -> Option<u64> {
        self.compression.context_window()
    }

    pub fn prompt_cache_ttl_secs(&self, interactive: bool) -> Option<u64> {
        self.primary.prompt_cache_ttl.ttl_secs(interactive)
    }

    pub fn browser_cdp_url(&self) -> Option<&str> {
        self.browser.cdp_url.as_deref()
    }

    pub fn set_browser_cdp_url(&mut self, url: Option<String>) {
        self.browser.cdp_url = url;
    }

    pub fn mcp_servers(&self) -> &[McpServerConfig] {
        &self.mcp_servers
    }

    pub fn set_mcp_servers(&mut self, servers: Vec<McpServerConfig>) {
        self.mcp_servers = servers;
    }

    pub fn set_root(&mut self, root: OsString) {
        self.root = root;
    }

    pub fn approval_policy(
        &self,
    ) -> Option<std::sync::Arc<hermes_runtime::approval_policy::ApprovalPolicy>> {
        self.approval_policy.clone()
    }

    /// Context window for status-bar display `(tokens, is_fallback)`:
    /// explicit config/provider window → known model table → 128K fallback.
    pub fn display_context_length(&self) -> (u64, bool) {
        hermes_runtime::model_metadata::resolve_display_context_length(
            self.context_length(),
            self.model(),
        )
    }

    pub fn events_json(&self) -> bool {
        self.events_json
    }
}

/// Prepare a single turn request originating from a GUI v2 local-owner command.
pub fn prepare_gui_turn(
    home: &Path,
    session_id: Option<String>,
    query: String,
    model: Option<String>,
    cwd: Option<String>,
    yolo: bool,
) -> Result<ChatRequest, String> {
    let args = ChatArgs {
        query: Some(query),
        oneshot: false,
        save_session: session_id.is_none(),
        resume: session_id,
        continue_last: false,
        max_turns: None,
        base_url: std::env::var("HERMES_BASE_URL")
            .ok()
            .filter(|s| !s.trim().is_empty()),
        model: model.or_else(|| {
            std::env::var("HERMES_MODEL")
                .ok()
                .filter(|s| !s.trim().is_empty())
        }),
        api_key: std::env::var("HERMES_API_KEY")
            .ok()
            .filter(|s| !s.trim().is_empty()),
        yolo,
        debug_log: None,
        events_json: false,
        ui: Some(UiModeArg::Plain),
    };
    let mut request = prepare(Some(home), args)?;
    // GUI turns are interactive sessions driven over the local owner v2 protocol even though the
    // background `hsr owner` process itself has no controlling TTY on stdin.
    request.single_query = false;
    request.detailed_events = true;
    request.approval_timeout_secs = request.terminal_approval_timeout_secs.or(Some(60));
    request.approval_policy = Some(std::sync::Arc::new(
        hermes_runtime::approval_policy::ApprovalPolicy::new(
            request.approvals.clone().with_profile_dir(home),
        ),
    ));
    if let Some(dir) = cwd.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()) {
        request.set_root(OsString::from(dir));
    }
    Ok(request)
}

/// Outcome of an explicit `/compress [focus]` command in the REPL.
pub enum ManualCompress {
    Applied { archived: usize },
    Unchanged,
    Skipped,
}

/// Compress a saved session immediately in place (REPL `/compress [focus]`), clearing any active
/// cooldown/anti-thrash state in `guard`.
pub async fn compress_session(
    home: &Path,
    request: &ChatRequest,
    session_id: &str,
    focus: Option<&str>,
    guard: &std::sync::Mutex<CompactionGuard>,
) -> Result<ManualCompress, String> {
    let root = Path::new(&request.root);
    let mut writer = block_in_place(|| SessionWriter::prepare_resume(home, session_id))
        .map_err(|error| error.to_string())?;
    let model = request
        .model_override
        .clone()
        .or_else(|| writer.saved_model().map(str::to_owned))
        .or_else(|| request.primary.model.clone())
        .filter(|value| !value.is_empty())
        .ok_or("model name is required")?;
    let mut compression = request.compression.clone();
    compression.infer_context_length(&model);
    let mut history = writer.take_history();
    let cache_scope = writer.session_id().or(request.state_scope.as_deref());
    let primary =
        request
            .primary
            .open_with_session(model.clone(), request.attempts, cache_scope)?;
    let summarizer = match &request.summary {
        Some(route) => Some(route.open(route.model.clone().unwrap_or(model), request.attempts)?),
        None => None,
    };
    let options = TurnOptions {
        single_query: false,
        journal: None,
        delegation: None,
        system_prompt_override: None,
        ephemeral_system_prompt: request.prompt.ephemeral_system_prompt.as_deref(),
        child: None,
        delegate_depth: 0,
        cancel_flag: None,
        steer_queue: None,
        user_queue: None,
        prefill: None,
        state_scope: request.state_scope.as_deref(),
        approval_policy: request.approval_policy.as_deref(),
        image_input_mode_text: request.image_input_mode_text,
        user_images: &[],
        mcp: None,
        web: Some(&request.web),
        browser: Some(&request.browser),
        memory: Some(&request.memory),
        vision: Some(&request.vision),
        vision_route: None,
        image_gen: Some(&request.image_gen),
        tts: Some(&request.tts),
        stt: Some(&request.stt),
        x_search: Some(&request.x_search),
        tools: &request.tools,
        root,
        profile: Some(home),
        session_id: writer.session_id(),
        max_turns: request.max_turns,
        approval_timeout_secs: request.approval_timeout_secs,
        terminal_approval_timeout_secs: request.terminal_approval_timeout_secs,
        terminal_local: request.terminal_local,
        compression: Some(&compression),
        keep_phone_numbers: request.keep_phone_numbers,
        stall_guards: request.stall_guards,
        intent_ack_continuation: &request.intent_ack_continuation,
        summarizer: summarizer.as_ref(),
        compaction_guard: Some(guard),
        unfinished: None,
        terminal_env: Some(&request.terminal_env),
        clarify_timeout_secs: request.clarify_timeout_secs,
    };
    block_in_place(|| history.capture_prompt(&options, &request.prompt, &primary));
    match history
        .compact(
            Some(home),
            root,
            &request.prompt,
            &compression,
            &primary,
            summarizer.as_ref(),
            CompactionTrigger::Manual { focus },
            Some(guard),
        )
        .await
    {
        CompactionOutcome::Applied => {
            let archived = block_in_place(|| writer.save_compaction(&history))
                .map_err(|error| error.to_string())?;
            Ok(ManualCompress::Applied { archived })
        }
        CompactionOutcome::Unchanged => Ok(ManualCompress::Unchanged),
        CompactionOutcome::Skipped => Ok(ManualCompress::Skipped),
    }
}
