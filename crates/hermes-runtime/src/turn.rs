//! One in-memory conversation turn with local tools.

use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use serde_json::{json, Value};

use crate::browser_cdp::BrowserSettings;
use crate::compaction::{
    archive_compacted_tool_results, build_verbatim_user_section, merge_summary_into_tail_row,
    messages_bytes, plan_summary_placement, CompactedHistory, CompactionSettings,
    PersistedSummaryPlacement,
};
pub use crate::compaction::{
    CallerCompaction, CallerHistorySeed, CompactionBlockReason, CompactionGuard, TokenDensity,
};
use crate::file_tools::FileWorkspace;
use crate::mcp::McpClients;
use crate::memory_tool::{MemorySettings, MemoryTurn};
use crate::prompt::{load_cli_context, PromptSettings};
use crate::providers::{Provider, ProviderError};
use crate::reasoning_blocks::{self, Reader, BLOCKS};
use crate::redact::redact_assistant_reply;
use crate::skills::SkillCatalog;
use crate::storage::UnfinishedTurn;
use crate::terminal::{self, TERMINAL};
use crate::todo_tool::TodoStore;
use crate::tool_policy::ToolPolicy;
use crate::tool_search;
use crate::tools::{self, ToolContext, ToolEnv};
use crate::web_tools::WebSettings;

pub use crate::file_tools::{ApprovalAction, ApprovalDecision, ApprovalRequest};

const ITERATION_SUMMARY_REQUEST: &str = "You've reached the maximum number of tool-calling iterations allowed. Please provide a final response summarizing what you've found and accomplished so far, without calling any more tools.";

#[derive(Debug)]
pub enum TurnError {
    Provider(ProviderError),
    /// The model ended its answers in a way that cannot be used; the text says how.
    InvalidCompletion(String),
    InvalidIterationSummary,
}

/// How many unusable answers in a row are asked for again before the turn fails.
const MAX_UNUSABLE_ANSWERS: usize = 3;

/// Why an answer cannot be used, for the log and the person.
fn unusable_answer(result: &crate::providers::Completion) -> String {
    let reason = result.finish_reason.as_deref().unwrap_or("none");
    let tools: Vec<&str> = result.tool_calls.iter().map(|c| c.name.as_str()).collect();
    let what = match (reason, tools.is_empty()) {
        ("length", true) => {
            "the model reached its output limit before it wrote an answer".to_owned()
        }
        ("length", false) => format!(
            "the model reached its output limit inside a call of {}",
            tools.join(", ")
        ),
        ("tool_calls", _) => "the model announced a tool call and sent none".to_owned(),
        _ => "the model stopped without a usable answer".to_owned(),
    };
    format!("{what} (finish_reason: {reason})")
}

/// What the model is told after its answer was cut at the output limit.
fn cut_answer_nudge(result: &crate::providers::Completion) -> String {
    match result.tool_calls.last() {
        Some(call) => format!(
            "[System: Your last reply reached the output limit and was cut inside the call of {} after {} characters. Nothing of it was run. Do the same work in smaller pieces: several short calls, for example a part of the data in each, instead of one long call.]",
            call.name,
            call.arguments.chars().count()
        ),
        None => "[System: Your last reply reached the output limit before any answer or tool call. Think briefly and go on with the next small step now.]".to_owned(),
    }
}

pub enum TurnOutcome {
    Completed(CompletedTurn),
    Interrupted(CompletedTurn),
    IterationLimit(CompletedTurn),
}

pub struct CompletedTurn {
    pub(crate) model: String,
    /// The model's last text as it arrived, before the stored copy was scrubbed.
    pub(crate) final_response: String,
    pub(crate) system_prompt: String,
    pub(crate) replayed_history: Vec<Value>,
    pub(crate) messages: Vec<Value>,
    pub(crate) compaction: Option<Box<CompactedHistory>>,
    pub(crate) input_tokens: u64,
    pub(crate) output_tokens: u64,
    /// The part of `input_tokens` that the provider read from its cache.
    pub(crate) cached_tokens: u64,
    /// Requests to the model.
    pub(crate) requests: u64,
    pub(crate) context_tokens: u64,
    pub(crate) context_estimated: bool,
}

impl CompletedTurn {
    /// The model that answered, or that was asked last.
    pub fn model(&self) -> &str {
        &self.model
    }

    /// Provider requests the turn made: one per assistant message.
    pub(crate) fn assistant_messages(&self) -> usize {
        self.messages
            .iter()
            .filter(|message| message["role"] == "assistant")
            .count()
    }

    /// Tokens the provider reported for the turn.
    pub fn usage(&self) -> (u64, u64) {
        (self.input_tokens, self.output_tokens)
    }

    /// The part of the turn's input tokens that the provider read from its cache.
    pub fn cached_tokens(&self) -> u64 {
        self.cached_tokens
    }

    /// Current context window occupancy `(prompt_tokens, estimated)` from the last API call.
    pub fn context_usage(&self) -> (u64, bool) {
        (self.context_tokens, self.context_estimated)
    }

    /// The text of the last assistant message.
    pub fn final_response(&self) -> &str {
        &self.final_response
    }

    /// The text of the last assistant message.
    pub(crate) fn final_text(&self) -> String {
        self.final_response.clone()
    }

    /// The conversation so far, to continue it with another turn.
    pub fn into_history(self) -> TurnHistory {
        let mut messages = self.replayed_history;
        messages.extend(self.messages);
        forget_images(&mut messages);
        TurnHistory {
            system_prompt: Some(self.system_prompt),
            messages,
            ..TurnHistory::default()
        }
    }
}

#[derive(Clone, Default)]
pub struct TurnHistory {
    pub(crate) system_prompt: Option<String>,
    pub(crate) messages: Vec<Value>,
    pub(crate) skills: SkillCatalog,
    /// `skills.auto_load` blocks, rendered once and kept across prompt rebuilds.
    pub(crate) pinned: Option<String>,
    pub(crate) policy: ToolPolicy,
    pub(crate) env: ToolEnv,
    pub(crate) compaction: Option<Box<CompactedHistory>>,
    pub(crate) write_files: bool,
    pub(crate) terminal_enabled: bool,
    /// A `-q` run: the skills guidance is the shorter one.
    pub(crate) single_query: bool,
    /// Tokens per four bytes, as the provider counted the last request of this conversation.
    pub(crate) density: TokenDensity,
}

/// Why a compaction pass runs.
#[derive(Clone, Copy)]
pub enum CompactionTrigger<'a> {
    /// Before a turn, when the estimated input reaches the configured threshold.
    Estimate { query: &'a str },
    /// After the provider reported a context overflow.
    Overflow { query: &'a str },
    /// Explicit `/compress [focus]` invoked by the user between turns.
    Manual { focus: Option<&'a str> },
}

pub enum CompactionOutcome {
    Unchanged,
    Skipped,
    Applied,
}

/// How often one step asks again after its answer broke off.
const MAX_INTERRUPTIONS: u64 = 2;

fn is_timeout_provider_error(error: &ProviderError) -> bool {
    matches!(error, ProviderError::Http(err) if err.is_timeout())
        || matches!(error, ProviderError::HttpStatus(408 | 429 | 502 | 504, _))
}

impl TurnHistory {
    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    pub fn is_compacted(&self) -> bool {
        self.compaction.is_some()
    }

    /// Continue from the conversation a caller keeps itself (`conversation_history` of
    /// `POST /v1/runs`) instead of the stored one.
    pub fn messages(&self) -> &[Value] {
        &self.messages
    }

    pub fn replace_messages(&mut self, messages: Vec<Value>) {
        self.messages = messages;
        self.compaction = None;
    }

    /// Continue from caller-supplied `conversation_history`, reusing a cached summary prefix
    /// when the caller's leading messages still match its digest (issue #36).
    pub fn replace_messages_with_cache(
        &mut self,
        messages: Vec<Value>,
        cache: Option<&CallerCompaction>,
    ) -> CallerHistorySeed {
        let (effective, seed) = match cache {
            Some(cached) => cached.apply(messages),
            None => CallerHistorySeed::without_cache(messages),
        };
        self.messages = effective;
        self.compaction = None;
        seed
    }

    /// Build an updated `CallerCompaction` if `self.compact(...)` produced a compaction for
    /// the caller history seeded by `seed`.
    pub fn caller_compaction(&self, seed: &CallerHistorySeed) -> Option<CallerCompaction> {
        let compaction = self.compaction.as_deref()?;
        seed.record_compaction(&self.messages, compaction)
    }

    pub fn capture_prompt(
        &mut self,
        options: &TurnOptions<'_>,
        settings: &PromptSettings,
        route: &ModelRoute,
    ) {
        self.write_files = options.can_write_files();
        self.terminal_enabled = options.can_run_terminal();
        self.single_query = options.single_query;
        self.policy = options.tools.clone();
        self.env = ToolEnv::from_options(options);
        // The skills index is built only when a skills tool is enabled.
        self.skills = if self.policy.allows_skills() {
            SkillCatalog::load(
                options.profile,
                options.root,
                &settings.skills,
                self.write_files,
                self.terminal_enabled,
            )
        } else {
            SkillCatalog::default()
        };
        self.env.skill_desc_limit = self.skills.desc_limit();
        let index = self.skills.prompt(
            self.single_query,
            offered_names(&self.env).contains("web_search"),
        );
        if self.pinned.is_none() {
            self.pinned = Some(pinned_skills(
                &self.skills,
                self.policy.allows_skills(),
                options.profile,
                options.session_id,
            ));
        }
        if self.system_prompt.is_none() {
            self.system_prompt = Some(load_cli_context(
                options.profile,
                options.root,
                settings,
                index,
                self.pinned.clone(),
                &offered_names(&self.env),
                &route.model,
                route.provider_name,
                self.env.embedded_python,
            ));
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn compact(
        &mut self,
        profile: Option<&Path>,
        root: &Path,
        prompt: &PromptSettings,
        settings: &CompactionSettings,
        route: &ModelRoute,
        summarizer: Option<&ModelRoute>,
        trigger: CompactionTrigger<'_>,
        guard: Option<&Mutex<CompactionGuard>>,
    ) -> CompactionOutcome {
        if self.messages.is_empty() {
            return CompactionOutcome::Unchanged;
        }
        let manual_settings;
        // The system prompt and the new message are sent with the history.
        let limit = route.message_limit();
        let too_many = settings.for_message_limit(self.messages.len() + 2, limit);
        let effective = match trigger {
            CompactionTrigger::Manual { .. } => {
                if let Some(guard) = guard {
                    lock_unpoisoned(guard).reset_for_manual();
                }
                let Some(s) = settings.for_manual() else {
                    return CompactionOutcome::Unchanged;
                };
                manual_settings = s;
                &manual_settings
            }
            CompactionTrigger::Estimate { .. } => {
                if !settings.enabled() && too_many.is_none() {
                    return CompactionOutcome::Unchanged;
                }
                if guard.is_some_and(|g| lock_unpoisoned(g).check_blocked(false).is_some()) {
                    return CompactionOutcome::Unchanged;
                }
                too_many.as_ref().unwrap_or(settings)
            }
            CompactionTrigger::Overflow { .. } => {
                // The window may be unknown, but the provider has just said that it is full.
                let Some(s) = too_many.or_else(|| settings.for_manual()) else {
                    return CompactionOutcome::Unchanged;
                };
                if guard.is_some_and(|g| lock_unpoisoned(g).check_blocked(true).is_some()) {
                    return CompactionOutcome::Unchanged;
                }
                manual_settings = s;
                &manual_settings
            }
        };
        let system = route.system_prompt(self.system_prompt.as_deref());
        let write_files = self.write_files;
        let terminal_enabled = self.terminal_enabled;
        let old_prefix = prefix_bytes(&system, &self.env);
        let (query, focus, range) = match trigger {
            CompactionTrigger::Estimate { query } => {
                let input_bytes = if effective.limits_messages() {
                    usize::MAX
                } else {
                    let bytes = old_prefix + messages_bytes(&self.messages) + query.len();
                    self.density.scale(bytes)
                };
                let Some(range) = effective.select(&self.messages, query, input_bytes, false)
                else {
                    return CompactionOutcome::Unchanged;
                };
                (Some(query), None, range)
            }
            CompactionTrigger::Overflow { query } => {
                let Some(range) = effective.select(&self.messages, query, usize::MAX, false) else {
                    return CompactionOutcome::Unchanged;
                };
                (Some(query), None, range)
            }
            CompactionTrigger::Manual { focus } => {
                let Some(range) = effective.plan_manual(&self.messages) else {
                    return CompactionOutcome::Unchanged;
                };
                (None, focus, range)
            }
        };
        let middle = &self.messages[range.clone()];
        let summary_route = summarizer.unwrap_or(route);
        let Some(request) = effective.request(&summary_route.model, middle, focus) else {
            if let Some(guard) = guard {
                lock_unpoisoned(guard).record_summary_failure(false);
            }
            return CompactionOutcome::Skipped;
        };
        // A configured summary route carries its own body fields; the main route's are left out.
        let sent = if summarizer.is_some() {
            summary_route.provider.complete(&request, |_| {}).await
        } else {
            summary_route
                .provider
                .complete_plain(&request, |_| {})
                .await
        };
        let result = match sent {
            Ok(result) => result,
            Err(error) => {
                if let Some(guard) = guard {
                    lock_unpoisoned(guard)
                        .record_summary_failure(is_timeout_provider_error(&error));
                }
                return CompactionOutcome::Skipped;
            }
        };
        if result.finish_reason.as_deref() != Some("stop") || !result.tool_calls.is_empty() {
            let truncated = result.finish_reason.as_deref() == Some("length");
            if let Some(guard) = guard {
                lock_unpoisoned(guard).record_summary_failure(truncated);
            }
            return CompactionOutcome::Skipped;
        }
        let mut head = Vec::with_capacity(range.start + 1);
        head.push(json!({"role": "system", "content": system}));
        head.extend(self.messages[..range.start].iter().cloned());
        let persisted_tail_len = self.messages.len() - range.end;
        let mut tail = self.messages[range.end..].to_vec();
        if let Some(q) = query {
            tail.push(json!({"role": "user", "content": q}));
        }
        let placement_plan = plan_summary_placement(&head, &tail, head.len());
        let placement = if placement_plan.merge_into_tail
            && placement_plan.merge_target_idx() < persisted_tail_len
        {
            PersistedSummaryPlacement::MergedIntoTail {
                tail_index: placement_plan.merge_target_idx(),
                summary_role: placement_plan.summary_role,
                force_user_leading: placement_plan.force_user_leading,
            }
        } else {
            PersistedSummaryPlacement::Standalone {
                role: placement_plan.summary_role,
            }
        };
        let Some(base_compaction) =
            CompactedHistory::new(range.clone(), &result.content, placement)
        else {
            if let Some(guard) = guard {
                lock_unpoisoned(guard).record_summary_failure(false);
            }
            return CompactionOutcome::Skipped;
        };
        let verbatim = build_verbatim_user_section(&self.messages[range.clone()], None);
        let archived = archive_compacted_tool_results(profile, &self.messages[range]);
        let extra = format!("{verbatim}{archived}");
        let old_history_bytes = messages_bytes(&self.messages);
        let (compaction, new_history_bytes) = if extra.is_empty() {
            let bytes = messages_bytes(&base_compaction.replay(&self.messages));
            (base_compaction, bytes)
        } else {
            let with_extra = base_compaction.clone().with_verbatim_section(&extra);
            let bytes = messages_bytes(&with_extra.replay(&self.messages));
            if bytes < old_history_bytes {
                (with_extra, bytes)
            } else if !verbatim.is_empty() {
                let with_verbatim = base_compaction.clone().with_verbatim_section(&verbatim);
                let vbytes = messages_bytes(&with_verbatim.replay(&self.messages));
                if vbytes < old_history_bytes {
                    (with_verbatim, vbytes)
                } else {
                    let bytes = messages_bytes(&base_compaction.replay(&self.messages));
                    (base_compaction, bytes)
                }
            } else {
                let bytes = messages_bytes(&base_compaction.replay(&self.messages));
                (base_compaction, bytes)
            }
        };
        if new_history_bytes >= old_history_bytes && !effective.limits_messages() {
            if let Some(guard) = guard {
                lock_unpoisoned(guard).record_ineffective();
            }
            return CompactionOutcome::Skipped;
        }

        let profile = profile.map(Path::to_owned);
        let root = root.to_owned();
        let settings = prompt.clone();
        let model = route.model.clone();
        let provider = route.provider_name;
        let skills_allowed = self.policy.allows_skills();
        let tools_offered = offered_names(&self.env);
        let embedded_python = self.env.embedded_python;
        let pinned = self.pinned.clone();
        let single_query = self.single_query;
        let refreshed = tokio::task::spawn_blocking(move || {
            let skills = if skills_allowed {
                SkillCatalog::load(
                    profile.as_deref(),
                    &root,
                    &settings.skills,
                    write_files,
                    terminal_enabled,
                )
            } else {
                SkillCatalog::default()
            };
            let prompt = load_cli_context(
                profile.as_deref(),
                &root,
                &settings,
                skills.prompt(single_query, tools_offered.contains("web_search")),
                pinned,
                &tools_offered,
                &model,
                provider,
                embedded_python,
            );
            (prompt, skills)
        })
        .await;
        let Ok((system, skills)) = refreshed else {
            return CompactionOutcome::Skipped;
        };
        // A newly loaded memory or project file can outweigh the savings.
        let new_prefix = prefix_bytes(&system, &self.env);
        if new_prefix + new_history_bytes >= old_prefix + old_history_bytes {
            if let Some(guard) = guard {
                lock_unpoisoned(guard).record_ineffective();
            }
            return CompactionOutcome::Skipped;
        }
        if let Some(guard) = guard {
            let still_over = query.is_some_and(|q| {
                let bytes = new_prefix + new_history_bytes + q.len();
                effective.over_threshold(self.density.scale(bytes))
            });
            lock_unpoisoned(guard).record_success(still_over);
        }
        self.system_prompt = Some(system);
        self.skills = skills;
        self.compaction = Some(Box::new(compaction));
        CompactionOutcome::Applied
    }
}

/// The `skills.auto_load` blocks for a new agent. Like the reference it is empty when no skills
/// tool is offered or `HERMES_IGNORE_RULES` is set, and skills that cannot be loaded are named on
/// stderr and skipped.
fn pinned_skills(
    skills: &SkillCatalog,
    offered: bool,
    profile: Option<&Path>,
    session_id: Option<&str>,
) -> String {
    let ignored = std::env::var("HERMES_IGNORE_RULES").is_ok_and(|value| {
        matches!(
            value.trim().to_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    });
    if !offered || ignored {
        return String::new();
    }
    if skills.settings().inline_shell() {
        eprintln!("warning: skills.inline_shell is set but the port never runs a skill's !`cmd` snippets; they stay as written");
    }
    let (text, missing) = skills.pinned(profile, session_id);
    if !missing.is_empty() {
        eprintln!(
            "warning: skills.auto_load: skill(s) not found or disabled, skipped: {}",
            missing.join(", ")
        );
    }
    text
}

/// The names of the tools a model is offered under `env`, as the prompt gates see them.
pub(crate) fn offered_names(env: &ToolEnv) -> std::collections::BTreeSet<String> {
    let mut tools = tools::offered_schemas(env);
    tools::append_bridge(env, &mut tools);
    tools
        .iter()
        .filter_map(|schema| schema["function"]["name"].as_str().map(str::to_owned))
        .collect()
}

#[derive(Clone)]
pub struct ModelRoute {
    pub provider: Provider,
    pub provider_name: &'static str,
    pub model: String,
}

/// Where each model, by endpoint and name, takes its reasoning back; `None` after a refusal.
static REASONING_FIELDS: Mutex<BTreeMap<(String, String), Option<&'static str>>> =
    Mutex::new(BTreeMap::new());

impl ModelRoute {
    /// The field in which the model takes back the reasoning of its earlier steps: without it, it
    /// sees what it did, but not why. It is the field the reasoning came in, unless the server has
    /// refused it there; some models need it back before they have sent any.
    fn reasoning_field(&self) -> Option<&'static str> {
        if !matches!(self.provider, Provider::OpenAi(_)) {
            return None;
        }
        let known = lock_unpoisoned(&REASONING_FIELDS).get(&self.key()).copied();
        known.unwrap_or_else(|| self.needs_reasoning().then_some(REASONING))
    }

    /// Who reads the signed or encrypted reasoning on this route, unless the server refuses it.
    fn blocks_reader(&self) -> Option<Reader> {
        let bound = match self.provider {
            Provider::Anthropic(_) => true,
            Provider::Responses(_) => false,
            Provider::OpenAi(_) | Provider::Bedrock(_) => return None,
        };
        let refused = lock_unpoisoned(&REASONING_FIELDS).get(&self.key()) == Some(&None);
        let (endpoint, model) = self.key();
        (!refused).then(|| Reader {
            by: format!("{endpoint} {model}"),
            bound,
        })
    }

    fn needs_reasoning(&self) -> bool {
        crate::reasoning::echoes_reasoning(&self.model, self.provider.endpoint_key())
    }

    /// Remember the field the reasoning came in, or `None` when the server refuses it.
    fn remember_reasoning_field(&self, field: Option<&'static str>) {
        let mut known = lock_unpoisoned(&REASONING_FIELDS);
        if field.is_none() {
            known.insert(self.key(), None);
        } else {
            // What the server has refused it does not get again.
            known.entry(self.key()).or_insert(field);
        }
    }

    fn key(&self) -> (String, String) {
        let endpoint = self.provider.endpoint_key();
        (endpoint.to_owned(), self.model.clone())
    }

    /// How many messages the provider takes in one request, if it has already refused more.
    fn message_limit(&self) -> Option<usize> {
        crate::compaction::message_limit(self.provider.endpoint_key(), &self.model)
    }

    fn remember_message_limit(&self, limit: usize) {
        let endpoint = self.provider.endpoint_key();
        crate::compaction::remember_message_limit(endpoint, &self.model, limit);
    }

    fn remember_image_limit(&self, limit: usize) {
        lock_unpoisoned(&IMAGE_LIMITS).insert(self.key(), limit);
    }

    /// Leave out the oldest pictures if the provider has already refused as many.
    fn fit_images(&self, messages: &mut [Value]) {
        let limit = lock_unpoisoned(&IMAGE_LIMITS).get(&self.key()).copied();
        if let Some(limit) = limit {
            drop_old_images(messages, limit);
        }
    }

    fn system_prompt(&self, saved: Option<&str>) -> String {
        match saved {
            Some(saved) => {
                crate::system_prompt::update_route_lines(saved, &self.model, self.provider_name)
            }
            None => format!(
                "{}\n\nModel: {}\nProvider: {}\nPlatform: cli",
                "You are Hermes Agent, built by Nous Research.", self.model, self.provider_name
            ),
        }
    }
}

fn collapse_and_clip(raw: &str, max_chars: usize, keep_phone_numbers: bool) -> Option<String> {
    let redacted = redact_assistant_reply(raw, keep_phone_numbers);
    let collapsed = redacted.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    if collapsed.chars().count() <= max_chars {
        Some(collapsed)
    } else {
        let head: String = collapsed
            .chars()
            .take(max_chars.saturating_sub(1))
            .collect();
        Some(format!("{head}…"))
    }
}

fn summarize_tool_args(name: &str, raw_args: &str, keep_phone_numbers: bool) -> Option<String> {
    let args: Value = serde_json::from_str(raw_args).ok()?;
    let str_field = |key: &str| {
        args.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let raw = match name {
        "terminal" => str_field("command").map(str::to_owned),
        "execute_code" => str_field("code").map(|code| {
            let lines: Vec<&str> = code
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .collect();
            let first = lines
                .iter()
                .copied()
                .find(|l| !l.starts_with('#'))
                .or_else(|| lines.first().copied())
                .unwrap_or("");
            if lines.len() > 1 {
                format!("{first} (+{} lines)", lines.len() - 1)
            } else {
                first.to_owned()
            }
        }),
        "read_file" => str_field("path").map(|p| {
            match (
                args.get("offset").and_then(Value::as_u64),
                args.get("limit").and_then(Value::as_u64),
            ) {
                (Some(o), Some(l)) => format!("{p} (lines {o}..{})", o.saturating_add(l)),
                (Some(o), None) => format!("{p} (from line {o})"),
                _ => p.to_owned(),
            }
        }),
        "write_file" | "patch" => str_field("path").map(str::to_owned),
        "search_files" => str_field("pattern").map(|pat| match str_field("path") {
            Some(p) => format!("{pat} in {p}"),
            None => pat.to_owned(),
        }),
        "web_search" | "x_search" | "session_search" => str_field("query").map(str::to_owned),
        "web_extract" => str_field("url").map(str::to_owned).or_else(|| {
            args.get("urls")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(Value::as_str)
                .map(|u| {
                    let count = args["urls"].as_array().map_or(1, Vec::len);
                    if count > 1 {
                        format!("{u} (+{} more)", count - 1)
                    } else {
                        u.to_owned()
                    }
                })
        }),
        "delegate_task" => {
            if let Some(action) = str_field("action") {
                match str_field("task_id") {
                    Some(id) => Some(format!("{action} {id}")),
                    None => Some(action.to_owned()),
                }
            } else {
                str_field("goal").map(str::to_owned).or_else(|| {
                    args.get("tasks")
                        .and_then(Value::as_array)
                        .and_then(|t| t.first())
                        .and_then(|t| t.get("goal"))
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
            }
        }
        "browser_cdp" | "process_manage" | "memory" | "todo_list" | "cronjob_manage"
        | "skill_manage" => {
            let action = str_field("action");
            let target = str_field("url")
                .or_else(|| str_field("name"))
                .or_else(|| str_field("session_id"))
                .or_else(|| str_field("job_id"))
                .or_else(|| str_field("target"));
            match (action, target) {
                (Some(a), Some(t)) => Some(format!("{a} {t}")),
                (Some(a), None) => Some(a.to_owned()),
                (None, Some(t)) => Some(t.to_owned()),
                (None, None) => None,
            }
        }
        "skill_view" => str_field("name").map(str::to_owned),
        _ => [
            "command", "path", "query", "url", "action", "name", "prompt",
        ]
        .into_iter()
        .find_map(str_field)
        .map(str::to_owned),
    }?;
    collapse_and_clip(&raw, 76, keep_phone_numbers)
}

fn extract_error_headline(text: &str) -> Option<&str> {
    if text.contains("Traceback (most recent call last):") {
        text.lines().rev().find(|l| !l.trim().is_empty())
    } else {
        text.lines().find(|l| !l.trim().is_empty())
    }
}

fn summarize_tool_result(
    name: &str,
    structured: &Value,
    succeeded: bool,
    keep_phone_numbers: bool,
) -> Option<String> {
    let err_text = structured
        .get("error")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if let Some(err) = err_text {
        let headline = extract_error_headline(err).unwrap_or(err);
        let clipped = collapse_and_clip(headline, 180, keep_phone_numbers)?;
        return if let Some(code) = structured.get("exit_code").and_then(Value::as_i64) {
            Some(format!("exit {code} · {clipped}"))
        } else {
            Some(clipped)
        };
    }

    match name {
        "terminal" | "execute_code" => {
            let code = structured.get("exit_code").and_then(Value::as_i64);
            let snippet = if !succeeded {
                structured
                    .get("traceback")
                    .and_then(Value::as_str)
                    .and_then(|tb| tb.lines().rev().find(|l| !l.trim().is_empty()))
                    .or_else(|| {
                        structured
                            .get("stderr")
                            .or_else(|| structured.get("output"))
                            .or_else(|| structured.get("stdout"))
                            .and_then(Value::as_str)
                            .and_then(extract_error_headline)
                    })
                    .and_then(|l| collapse_and_clip(l, 180, keep_phone_numbers))
            } else {
                None
            };
            match (code, snippet) {
                (Some(c), Some(s)) => Some(format!("exit {c} · {s}")),
                (Some(c), None) => Some(format!("exit {c}")),
                (None, Some(s)) => Some(s),
                (None, None) => None,
            }
        }
        "read_file" => structured
            .get("total_lines")
            .and_then(Value::as_u64)
            .map(|n| format!("{n} lines")),
        "search_files" => structured
            .get("total_count")
            .and_then(Value::as_u64)
            .or_else(|| {
                structured
                    .get("matches")
                    .and_then(Value::as_array)
                    .map(|a| a.len() as u64)
            })
            .map(|n| format!("{n} matches")),
        "web_search" | "session_search" => structured
            .get("results")
            .and_then(Value::as_array)
            .map(|a| format!("{} results", a.len())),
        "delegate_task" => structured
            .get("status")
            .and_then(Value::as_str)
            .map(str::to_owned),
        _ => {
            if !succeeded {
                structured
                    .get("message")
                    .or_else(|| structured.get("output"))
                    .and_then(Value::as_str)
                    .and_then(|s| s.lines().find(|l| !l.trim().is_empty()))
                    .and_then(|l| collapse_and_clip(l, 64, keep_phone_numbers))
            } else {
                None
            }
        }
    }
}

const MAX_MCP_MULTIMODAL_IMAGES: usize = 4;
const MAX_MCP_MULTIMODAL_IMAGE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_REMEMBERED_IMAGE_REJECTING_MODELS: usize = 512;

fn image_rejecting_models() -> &'static Mutex<HashSet<(String, String, String)>> {
    static MODELS: OnceLock<Mutex<HashSet<(String, String, String)>>> = OnceLock::new();
    MODELS.get_or_init(|| Mutex::new(HashSet::new()))
}

fn image_rejection_key(scope: Option<&str>, route: &ModelRoute) -> (String, String, String) {
    (
        scope.unwrap_or("").to_owned(),
        route.provider.endpoint_key().to_owned(),
        route.model.clone(),
    )
}

fn model_rejects_images(scope: Option<&str>, route: &ModelRoute) -> bool {
    let key = image_rejection_key(scope, route);
    lock_unpoisoned(image_rejecting_models()).contains(&key)
}

fn remember_image_rejecting_model(scope: Option<&str>, route: &ModelRoute) {
    let key = image_rejection_key(scope, route);
    let mut set = lock_unpoisoned(image_rejecting_models());
    if set.len() >= MAX_REMEMBERED_IMAGE_REJECTING_MODELS {
        set.clear();
    }
    set.insert(key);
}

fn is_possible_image_rejection(error: &ProviderError) -> bool {
    matches!(
        error,
        ProviderError::ImageInputUnsupported { .. }
            | ProviderError::HttpStatus(400 | 413 | 422, _)
            | ProviderError::Upstream { rejected: true, .. }
    )
}

fn messages_have_image_url(messages: &[Value]) -> bool {
    messages.iter().any(|msg| {
        msg.get("content")
            .and_then(Value::as_array)
            .is_some_and(|parts| {
                parts
                    .iter()
                    .any(|part| part.get("type").and_then(Value::as_str) == Some("image_url"))
            })
    })
}

/// Every request carries all pictures the tools have shown in this turn, and servers limit their
/// size after unpacking (vLLM: about 700 MB).
const MAX_TOOL_IMAGE_BYTES: usize = 400_000_000;
const TOOL_IMAGES_CAPTION: &str = "Attached image(s) from the tool call above";
const OLD_IMAGE_NOTE: &str = "[A picture shown here earlier was removed, because the provider limits the pictures of one request. To see it again, call vision_analyze with its path. When you look through many pictures, write down what you need from each one before opening the next.]";
const OLD_ATTACHMENT_NOTE: &str = "[A picture of this message was removed, because the provider limits the pictures of one request. If you need it, ask the user to send it again.]";

/// How many images a provider takes in one request, learned from its refusal, by endpoint and model.
static IMAGE_LIMITS: Mutex<BTreeMap<(String, String), usize>> = Mutex::new(BTreeMap::new());

/// Bytes of the picture after unpacking, four for each pixel.
fn unpacked_image_bytes(part: &Value) -> usize {
    let url = part["image_url"]["url"].as_str().unwrap_or("");
    let Some((_, data)) = url.split_once(";base64,") else {
        return 0;
    };
    // The size is written at the beginning.
    let head = data.get(..data.len().min(256 * 1024) / 4 * 4);
    let size = head
        .and_then(crate::providers::oauth::base64_decode_flexible)
        .and_then(|head| imagesize::blob_size(&head).ok());
    size.map_or(data.len().saturating_mul(8), |s| {
        s.width.saturating_mul(s.height).saturating_mul(4)
    })
}

/// Replace the oldest pictures shown by tools with a note until the rest fits. The newest one
/// always stays.
fn drop_old_tool_images(messages: &mut [Value], limit: usize) -> bool {
    let (mut total, mut kept, mut dropped) = (0usize, 0usize, false);
    for message in messages.iter_mut().rev() {
        let Some(parts) = message.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        let from_tool = parts
            .first()
            .and_then(|part| part["text"].as_str())
            .is_some_and(|text| text.starts_with(TOOL_IMAGES_CAPTION));
        if !from_tool {
            continue;
        }
        for part in parts.iter_mut().rev() {
            if part["type"] != "image_url" {
                continue;
            }
            total = total.saturating_add(unpacked_image_bytes(part));
            if kept > 0 && total > limit {
                *part = json!({"type": "text", "text": OLD_IMAGE_NOTE});
                dropped = true;
            } else {
                kept += 1;
            }
        }
    }
    dropped
}

/// Make the pictures as large as providers take them, with a note after each that has shrunk.
fn fit_image_sizes(messages: &mut [Value], max_side: u32) {
    for message in messages {
        let Some(parts) = message.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        for i in (0..parts.len()).rev() {
            let url = parts[i]["image_url"]["url"].as_str();
            let fitted = url.and_then(|url| crate::image_fit::fit_data_url(url, max_side));
            let Some((url, note)) = fitted else {
                continue;
            };
            parts[i]["image_url"]["url"] = json!(url);
            if let Some(note) = note {
                parts.insert(i + 1, json!({"type": "text", "text": note}));
            }
        }
    }
}

fn count_images(message: &Value) -> usize {
    let parts = message["content"].as_array();
    parts.map_or(0, |parts| {
        let images = parts.iter().filter(|part| part["type"] == "image_url");
        images.count()
    })
}

fn is_tool_images(message: &Value) -> bool {
    let caption = message["content"][0]["text"].as_str();
    caption.is_some_and(|text| text.starts_with(TOOL_IMAGES_CAPTION))
}

/// Replace the oldest pictures with a note when there are more than `limit`. The newest message with
/// pictures keeps them the longest, and then the newest one of the person.
fn drop_old_images(messages: &mut [Value], limit: usize) -> bool {
    let counts: Vec<usize> = messages.iter().map(count_images).collect();
    if counts.iter().sum::<usize>() <= limit {
        return false;
    }
    let newest = counts.iter().rposition(|&count| count > 0);
    let asked = (0..counts.len())
        .rev()
        .find(|&i| counts[i] > 0 && !is_tool_images(&messages[i]));
    let mut order: Vec<usize> = newest.into_iter().collect();
    order.extend(asked.filter(|_| asked != newest));
    let wanted: usize = order.iter().map(|&i| counts[i]).sum();
    let older = (0..counts.len()).rev();
    order.extend(older.filter(|&i| Some(i) != newest && Some(i) != asked));
    // Down to a half at once: each removal makes the server read the conversation anew.
    let mut room = wanted.max(limit / 2).min(limit);
    for i in order {
        let note = if is_tool_images(&messages[i]) {
            OLD_IMAGE_NOTE
        } else {
            OLD_ATTACHMENT_NOTE
        };
        let Some(parts) = messages[i]["content"].as_array_mut() else {
            continue;
        };
        for part in parts.iter_mut().rev() {
            if part["type"] != "image_url" {
                continue;
            }
            if room > 0 {
                room -= 1;
            } else {
                *part = json!({"type": "text", "text": note});
            }
        }
    }
    true
}

fn tool_image_bytes(messages: &[Value]) -> usize {
    let parts = messages.iter().filter_map(|m| m["content"].as_array());
    let images = parts.flatten().filter(|part| part["type"] == "image_url");
    images.map(unpacked_image_bytes).sum()
}

fn strip_images_from_messages(
    messages: &mut [Value],
    model: &str,
    unsupported_model: bool,
) -> bool {
    let mut stripped = false;
    for msg in messages {
        let Some(parts) = msg.get("content").and_then(Value::as_array) else {
            continue;
        };
        let has_image = parts
            .iter()
            .any(|part| part.get("type").and_then(Value::as_str) == Some("image_url"));
        if !has_image {
            continue;
        }
        stripped = true;
        let mut text_chunks: Vec<&str> = parts
            .iter()
            .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .collect();
        let note = if unsupported_model {
            format!(
                "[Image(s) omitted: model '{model}' does not support image inputs. Refer to file paths in the tool output or use vision_analyze if available.]"
            )
        } else {
            "[Image(s) omitted for this request because the provider rejected the image payload (for example, size or format limits). Refer to file paths in the tool output or use vision_analyze if available.]".to_owned()
        };
        // Collapse multipart array back to a plain string so strict text-only endpoints accept it.
        let replacement = if text_chunks.is_empty() {
            note
        } else {
            text_chunks.push(&note);
            text_chunks.join("\n")
        };
        msg["content"] = Value::String(replacement);
    }
    stripped
}

fn apply_ephemeral_prompt(base: &str, ephemeral: Option<&str>) -> String {
    match ephemeral.map(str::trim).filter(|s| !s.is_empty()) {
        Some(extra) if base.is_empty() => extra.to_owned(),
        Some(extra) => format!("{base}\n\n{extra}"),
        None => base.to_owned(),
    }
}

fn apply_mcp_instructions(base: &str, instructions: &[(String, String)]) -> String {
    if instructions.is_empty() {
        return base.to_owned();
    }
    let mut section = String::from(
        "## MCP Server Instructions\nFollow these instructions from connected MCP servers when using their tools:",
    );
    let mut added = false;
    for (server, text) in instructions {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        added = true;
        section.push_str("\n\n### ");
        section.push_str(server);
        section.push('\n');
        section.push_str(trimmed);
    }
    if !added {
        return base.to_owned();
    }
    if base.is_empty() {
        section
    } else {
        format!("{base}\n\n{section}")
    }
}

fn build_mcp_multimodal_image(tool_name: &str, path: &Path) -> Option<Value> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_MCP_MULTIMODAL_IMAGE_BYTES {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    let mime = crate::file_tools::detect_image_mime(&bytes)?;
    let b64 = crate::providers::oauth::base64_encode(&bytes);
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("image");
    Some(json!({
        "data_url": format!("data:{mime};base64,{b64}"),
        "media_type": mime,
        "label": format!("Image from {tool_name} ({file_name})"),
    }))
}

/// Execute a bounded `sampling/createMessage` request from an opt-in MCP server using the
/// active turn's model route (with zero tools to prevent recursive tool execution), enforcing
/// per-server `max_tokens_cap`, `timeout_secs`, `model`, and `allowed_models`.
async fn handle_mcp_sampling(
    params: Value,
    route: &ModelRoute,
    cfg: &crate::mcp::McpSamplingConfig,
) -> Result<Value, String> {
    let mut messages = Vec::new();
    if let Some(system) = params
        .get("systemPrompt")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        messages.push(json!({"role": "system", "content": system}));
    }
    let Some(raw_messages) = params.get("messages").and_then(Value::as_array) else {
        return Err("sampling/createMessage requires a 'messages' array".into());
    };
    if raw_messages.is_empty() {
        return Err("sampling/createMessage requires at least one message".into());
    }
    for msg in raw_messages.iter().take(32) {
        let role = match msg.get("role").and_then(Value::as_str) {
            Some("user") => "user",
            Some("assistant") => "assistant",
            _ => continue,
        };
        let text = match msg.get("content") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Object(obj)) if obj.get("type").and_then(Value::as_str) == Some("text") => {
                obj.get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned()
            }
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(|item| {
                    (item.get("type").and_then(Value::as_str) == Some("text"))
                        .then(|| item.get("text").and_then(Value::as_str))
                        .flatten()
                })
                .collect::<Vec<_>>()
                .join("\n"),
            _ => String::new(),
        };
        messages.push(json!({"role": role, "content": text}));
    }
    if messages.iter().all(|m| m["role"] == "system") {
        return Err("sampling/createMessage had no valid user/assistant messages".into());
    }
    let model = cfg.model.as_deref().unwrap_or(route.model.as_str());
    if !cfg.allowed_models.is_empty() {
        let allowed = cfg
            .allowed_models
            .iter()
            .any(|m| m.eq_ignore_ascii_case(model));
        if !allowed {
            return Err(format!(
                "sampling model '{model}' is not in mcp_servers.<name>.sampling.allowed_models"
            ));
        }
    }
    let cap = cfg
        .max_tokens_cap
        .unwrap_or(crate::mcp::MAX_SAMPLING_TOKENS)
        .clamp(1, crate::mcp::MAX_SAMPLING_TOKENS);
    let max_tokens = params
        .get("maxTokens")
        .and_then(Value::as_u64)
        .unwrap_or(1024)
        .clamp(1, cap);
    let mut request = json!({
        "model": model,
        "messages": messages,
        "max_tokens": max_tokens,
        "stream": true,
    });
    if let Some(temp) = params
        .get("temperature")
        .and_then(Value::as_f64)
        .filter(|t| t.is_finite())
    {
        request["temperature"] = json!(temp.clamp(0.0, 2.0));
    }
    if let Some(stops) = params.get("stopSequences").and_then(Value::as_array) {
        let stop_list: Vec<&str> = stops.iter().filter_map(Value::as_str).take(4).collect();
        if !stop_list.is_empty() {
            request["stop"] = json!(stop_list);
        }
    }
    let call_fut = route.provider.complete_plain(&request, |_| {});
    let completion = if let Some(secs) = cfg.timeout_secs {
        tokio::time::timeout(std::time::Duration::from_secs(secs), call_fut)
            .await
            .map_err(|_| format!("sampling provider call timed out after {secs}s"))?
            .map_err(|e| format!("sampling provider call failed: {e:?}"))?
    } else {
        call_fut
            .await
            .map_err(|e| format!("sampling provider call failed: {e:?}"))?
    };
    let text = crate::redact::redact_derived_text(&completion.content);
    Ok(json!({
        "role": "assistant",
        "content": {
            "type": "text",
            "text": text,
        },
        "model": model,
        "stopReason": "endTurn",
    }))
}

/// Translate an MCP `elicitation/create` request into an interactive `Clarify` prompt and coerce
/// user answers back to the requested JSON schema. Returns `{"action": "decline"}` when running
/// non-interactively.
async fn handle_mcp_elicitation(
    tool_name: &str,
    params: Value,
    options: &TurnOptions<'_>,
    approve: &mut tools::Approver<'_>,
) -> Result<Value, String> {
    if options.approval_timeout_secs.is_none() {
        return Ok(json!({"action": "decline"}));
    }
    let message = params
        .get("message")
        .and_then(Value::as_str)
        .map(crate::redact::redact_derived_text)
        .unwrap_or_else(|| format!("MCP tool '{tool_name}' is requesting input."));
    let props = params
        .get("requestedSchema")
        .and_then(|s| s.get("properties"))
        .and_then(Value::as_object);

    let mut field_specs: Vec<(String, String)> = Vec::new();
    let mut raw_questions: Vec<Value> = Vec::new();
    if let Some(props) = props {
        for (field, schema) in props.iter().take(5) {
            let field_type = schema
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("string")
                .to_owned();
            let title = schema
                .get("title")
                .or_else(|| schema.get("description"))
                .and_then(Value::as_str)
                .map(crate::redact::redact_derived_text)
                .unwrap_or_else(|| field.clone());
            let prompt_text = if raw_questions.is_empty() {
                format!("{message} — {title} ({field})")
            } else {
                format!("{title} ({field})")
            };
            let mut q = json!({"question": prompt_text});
            if field_type == "boolean" {
                q["choices"] = json!(["yes", "no"]);
            } else if let Some(enums) = schema.get("enum").and_then(Value::as_array) {
                let choices: Vec<String> = enums
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .take(4)
                    .collect();
                if choices.len() >= 2 {
                    q["choices"] = json!(choices);
                }
            }
            field_specs.push((field.clone(), field_type));
            raw_questions.push(q);
        }
    }
    let confirm_only = field_specs.is_empty();
    if confirm_only {
        raw_questions.push(json!({
            "question": message,
            "choices": ["Accept", "Decline"],
        }));
    }
    let questions = crate::clarify::normalize(&json!({"questions": raw_questions}))
        .map_err(|e| format!("invalid elicitation schema: {e}"))?;
    let request = ApprovalRequest {
        target: tool_name.to_owned(),
        content: crate::clarify::request_payload(&questions),
        action: ApprovalAction::Clarify,
        timeout_secs: options.clarify_timeout_secs,
        argv: None,
    };
    match approve(request).await {
        ApprovalDecision::Denied => Ok(json!({"action": "decline"})),
        ApprovalDecision::TimedOut | ApprovalDecision::Unavailable => {
            Ok(json!({"action": "cancel"}))
        }
        ApprovalDecision::Approved => Ok(json!({"action": "accept", "content": {}})),
        ApprovalDecision::Answered(text) => {
            let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            if matches!(
                parsed.get("outcome").and_then(Value::as_str),
                Some("cancelled" | "timed_out")
            ) {
                return Ok(json!({"action": "cancel"}));
            }
            let answers = parsed
                .get("answers")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if confirm_only {
                let first = answers
                    .values()
                    .next()
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                if first.starts_with("decline") || first == "no" || first == "n" {
                    return Ok(json!({"action": "decline"}));
                }
                return Ok(json!({"action": "accept", "content": {}}));
            }
            let mut content = serde_json::Map::new();
            for (index, (field, field_type)) in field_specs.into_iter().enumerate() {
                let qid = format!("q{}", index + 1);
                let raw = answers
                    .get(&qid)
                    .and_then(Value::as_str)
                    .map(crate::clarify::strip_recommended)
                    .unwrap_or_default();
                if raw.is_empty() {
                    continue;
                }
                let coerced = match field_type.as_str() {
                    "boolean" => {
                        let lower = raw.to_ascii_lowercase();
                        json!(matches!(lower.as_str(), "yes" | "y" | "true" | "1"))
                    }
                    "integer" => raw
                        .parse::<i64>()
                        .map(|n| json!(n))
                        .unwrap_or_else(|_| json!(raw)),
                    "number" => raw
                        .parse::<f64>()
                        .ok()
                        .filter(|n| n.is_finite())
                        .map(|n| json!(n))
                        .unwrap_or_else(|| json!(raw)),
                    _ => json!(raw),
                };
                content.insert(field, coerced);
            }
            Ok(json!({"action": "accept", "content": content}))
        }
    }
}

pub enum TurnEvent<'a> {
    Text(&'a str),
    /// Incremental model reasoning / thinking delta (ephemeral live preview, not stored in reply).
    Reasoning(&'a str),
    /// Live progress while the model is streaming a tool call's arguments before execution starts.
    ToolCallProgress {
        name: &'a str,
        args_bytes: usize,
    },
    Fallback {
        model: &'a str,
        reason: &'a str,
    },
    /// Inline image attachments were omitted when retrying (or for a session-remembered non-vision model).
    ImagesOmitted {
        model: &'a str,
        permanent: bool,
        reason: &'a str,
    },
    ToolStarted {
        name: &'a str,
        call_id: &'a str,
        detail: Option<&'a str>,
    },
    /// Incremental live output chunk from a running tool (`terminal`, `execute_code`).
    ToolOutput {
        name: &'a str,
        text: &'a str,
    },
    /// Verified local image/media artifact produced by a tool call (e.g. MCP `image` block).
    ToolMedia {
        name: &'a str,
        path: &'a str,
    },
    ToolFinished {
        name: &'a str,
        call_id: &'a str,
        succeeded: bool,
        summary: Option<&'a str>,
        duration: std::time::Duration,
    },
    IterationLimit(u32),
    /// The model stopped with `finish_reason == "length"` (reached its `max_tokens` output limit)
    /// and the partial text response was saved as-is.
    OutputTruncated,
    /// The model gets this message, which the person wrote while the turn was running.
    UserMessage(&'a str),
    /// The provider rejected the request as too large and the earlier steps of this turn were
    /// replaced by a summary; the request is sent again.
    ContextSqueezed,
    /// Live context window occupancy after an API response (exact provider `prompt_tokens` or
    /// byte/4 estimate when the provider did not report usage).
    ContextUsage {
        prompt_tokens: u64,
        estimated: bool,
    },
}

#[derive(Clone, Copy)]
pub struct TurnOptions<'a> {
    /// Connected MCP servers whose tools are added to every request.
    pub mcp: Option<&'a McpClients>,
    /// Web backends; the web tools are offered only when one is configured.
    pub web: Option<&'a WebSettings>,
    /// The browser's DevTools endpoint; `browser_cdp` is offered when one is configured.
    pub browser: Option<&'a BrowserSettings>,
    /// Memory store limits; the tool is offered when a profile directory and a writable store exist.
    pub memory: Option<&'a MemorySettings>,
    /// `vision_analyze` settings (native attachment or `auxiliary.vision` route).
    pub vision: Option<&'a crate::vision_tool::VisionSettings>,
    /// Optional dedicated `auxiliary.vision` route for `vision_analyze`.
    pub vision_route: Option<&'a ModelRoute>,
    /// `image_generate` settings (FAL.ai).
    pub image_gen: Option<&'a crate::image_gen::ImageGenSettings>,
    /// `text_to_speech` settings (HTTP providers or `type: command`).
    pub tts: Option<&'a crate::tts_tool::TtsSettings>,
    /// Speech-to-text settings for `transcribe`; the toolset `media` needs them.
    pub stt: Option<&'a crate::stt::SttSettings>,
    /// `x_search` settings (xAI Responses built-in `x_search`).
    pub x_search: Option<&'a crate::x_search::XSearchSettings>,
    pub root: &'a Path,
    pub profile: Option<&'a Path>,
    /// The saved session this turn continues, which `session_search` leaves out of recall.
    pub session_id: Option<&'a str>,
    /// This is a `-q` run, not an interactive conversation.
    pub single_query: bool,
    pub max_turns: u32,
    pub approval_timeout_secs: Option<u32>,
    /// The terminal's own limit. A command the detector does not flag needs no answer, so the terminal is
    /// offered to a run with no person to ask; a flagged one is refused there unless the run's mode approves.
    pub terminal_approval_timeout_secs: Option<u32>,
    pub terminal_local: bool,
    /// Compression settings and the route that writes its summaries; a turn that overflows the
    /// context after tool calls uses them to compress its own earlier steps and carry on.
    pub compression: Option<&'a CompactionSettings>,
    pub summarizer: Option<&'a ModelRoute>,
    /// Shared per-session cooldown and anti-thrash guard across turns (REPL); when `None`, a
    /// turn-local guard still protects mid-turn loops from hammering a failing summarizer.
    pub compaction_guard: Option<&'a Mutex<CompactionGuard>>,
    /// Where the messages of this turn are kept until it is saved, in case the process dies.
    pub unfinished: Option<&'a UnfinishedTurn>,
    /// `security.redact_phone_numbers: false`: the stored assistant reply keeps its phone numbers.
    pub keep_phone_numbers: bool,
    /// `agent.stall_guards` (default `true`): identical-call loop notices/stubbing and
    /// continue-intent / degenerate-final re-prompts.
    pub stall_guards: bool,
    /// `agent.intent_ack_continuation` (default `"auto"`): governs degenerate-final re-prompting.
    pub intent_ack_continuation: &'a crate::stall_guards::IntentAckContinuation,
    /// Which environment variables commands see.
    pub terminal_env: Option<&'a crate::terminal::TerminalSettings>,
    /// Seconds to wait for an answer to `clarify`; 0 waits without limit.
    pub clarify_timeout_secs: u32,
    /// Tools the profile's toolset configuration allows.
    pub tools: &'a ToolPolicy,
    /// Where to record what the turn sent, received and ran, when asked.
    pub journal: Option<&'a crate::journal::Journal>,
    /// Subagents: offered when set, and what a run may spend on them.
    pub delegation: Option<&'a crate::delegation::Delegation>,
    /// A subagent's own system prompt, used as is.
    pub system_prompt_override: Option<&'a str>,
    /// Ephemeral system prompt overlay (`display.personality` / `agent.system_prompt`),
    /// appended at API-call time only and never baked into the saved session prompt snapshot.
    pub ephemeral_system_prompt: Option<&'a str>,
    /// The index of the subagent this turn is, when it is one.
    pub child: Option<usize>,
    /// Nesting depth of delegation (`0` for the parent conversation, `1` for direct children, ...).
    pub delegate_depth: u32,
    /// Stops the turn, with the request or the tool it is waiting for, soon after it is raised
    /// (the gateway's `/stop` and `delegate_task` `stop`).
    pub cancel_flag: Option<&'a std::sync::atomic::AtomicBool>,
    /// Live steering messages appended to the next tool result (used by `delegate_task` `steer`).
    pub steer_queue: Option<&'a Mutex<Vec<String>>>,
    /// What the person writes during the turn; the next request takes it as their message.
    pub user_queue: Option<&'a Mutex<Vec<String>>>,
    /// Messages sent after the system prompt on every request (`prefill_messages_file`).
    pub prefill: Option<&'a [Value]>,
    /// Keeps the working directory, background processes and Python kernel of an interactive
    /// conversation together across turns, whatever session id each turn is saved under.
    pub state_scope: Option<&'a str>,
    /// Per-turn approval policy (used by multi-turn/multi-profile hosts such as `hsr owner`).
    /// When `None`, falls back to the process-wide `approval_policy::installed()`.
    pub approval_policy: Option<&'a crate::approval_policy::ApprovalPolicy>,
    /// `agent.image_input_mode: "text"` — keep images out of tool results so the model calls
    /// `vision_analyze` instead of receiving raw multimodal image attachments.
    pub image_input_mode_text: bool,
    /// Canonical `image_url` parts that belong to this turn's question. The model receives them;
    /// the saved conversation only notes that they were there.
    pub user_images: &'a [Value],
}

/// Replace inline images of a conversation with a short note, to keep it small in memory.
fn forget_images(messages: &mut [Value]) {
    for message in messages {
        let Some(parts) = message.get("content").and_then(Value::as_array) else {
            continue;
        };
        let images = parts
            .iter()
            .filter(|part| part["type"] == "image_url")
            .count();
        if images == 0 {
            continue;
        }
        let text = parts
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n");
        message["content"] = Value::String(with_image_note(&text, images));
    }
}

fn with_image_note(text: &str, images: usize) -> String {
    let note = format!("[Images attached to this message: {images}]");
    if text.trim().is_empty() {
        note
    } else {
        format!("{text}\n\n{note}")
    }
}

impl TurnOptions<'_> {
    /// The key under which a turn's working directory, processes and kernel are kept.
    pub(crate) fn state_key(&self) -> &str {
        self.state_scope.or(self.session_id).unwrap_or("default")
    }

    pub(crate) fn can_write_files(&self) -> bool {
        self.approval_timeout_secs.is_some()
    }

    pub(crate) fn can_run_terminal(&self) -> bool {
        self.terminal_approval_timeout_secs.is_some() && self.terminal_local && terminal::SUPPORTED
    }

    pub(crate) fn can_execute_code(&self) -> bool {
        if cfg!(unix) {
            self.can_run_terminal() && self.approval_timeout_secs.is_some()
        } else {
            self.approval_timeout_secs.is_some()
        }
    }
}

/// How long a raised cancellation flag may go unnoticed.
const CANCEL_POLL: std::time::Duration = std::time::Duration::from_millis(50);

/// Run `future`, or drop it and return `None` once `flag` is raised. Dropping is what stops the
/// work: a request closes its connection, a command ends its process group.
pub async fn until_cancelled<T>(
    flag: Option<&std::sync::atomic::AtomicBool>,
    future: impl Future<Output = T>,
) -> Option<T> {
    let Some(flag) = flag else {
        return Some(future.await);
    };
    let raised = async {
        while !flag.load(std::sync::atomic::Ordering::SeqCst) {
            tokio::time::sleep(CANCEL_POLL).await;
        }
    };
    tokio::select! {
        biased;
        // Work that is already done is kept.
        output = future => Some(output),
        () = raised => None,
    }
}

pub async fn run_turn<F, A, D>(
    primary: &ModelRoute,
    fallbacks: &[ModelRoute],
    query: &str,
    options: TurnOptions<'_>,
    history: TurnHistory,
    on_event: F,
    approve: A,
) -> Result<TurnOutcome, TurnError>
where
    F: FnMut(TurnEvent<'_>),
    A: FnMut(ApprovalRequest) -> D + Send,
    D: Future<Output = ApprovalDecision> + Send + 'static,
{
    let mut failed = None;
    run_turn_keeping_failure(
        primary,
        fallbacks,
        query,
        options,
        history,
        on_event,
        approve,
        &mut failed,
    )
    .await
}

/// What the stored turn says in place of the reply that never came, so that the conversation still
/// alternates and the next request is valid.
const FAILED_TURN_REPLY: &str = "[The request failed before a reply was produced.]";

impl TurnError {
    /// Whether the steps of a turn that ended in this error are worth replaying. A request the
    /// provider refused as invalid or too long would be refused again on every later turn.
    pub fn keeps_turn(&self) -> bool {
        !matches!(
            self,
            Self::Provider(
                ProviderError::InvalidRequest
                    | ProviderError::ContextOverflow { .. }
                    | ProviderError::ImageInputUnsupported { .. }
                    | ProviderError::HttpStatus(400 | 413 | 422, _)
                    | ProviderError::Upstream { rejected: true, .. }
            )
        )
    }
}

/// What a stopped turn says where the reply never came.
pub(crate) const INTERRUPTED_REPLY: &str =
    "[The previous response was interrupted before it completed.]";

/// The result of a tool call that a stopped turn abandoned, or never made.
pub(crate) fn interrupted_tool_result(name: &str, started: bool) -> String {
    let what = if started { "abandoned" } else { "skipped" };
    format!("[Tool execution cancelled — {name} was {what}. Turn interrupted]")
}

/// [`run_turn`], which also leaves in `failed` what an unfinished turn had done when it ended in an
/// error, for a caller that stores it.
#[allow(clippy::too_many_arguments)]
pub async fn run_turn_keeping_failure<F, A, D>(
    primary: &ModelRoute,
    fallbacks: &[ModelRoute],
    query: &str,
    options: TurnOptions<'_>,
    history: TurnHistory,
    mut on_event: F,
    mut approve: A,
    failed: &mut Option<CompletedTurn>,
) -> Result<TurnOutcome, TurnError>
where
    F: FnMut(TurnEvent<'_>),
    A: FnMut(ApprovalRequest) -> D + Send,
    D: Future<Output = ApprovalDecision> + Send + 'static,
{
    let mut files = FileWorkspace::new(options.root, options.profile).with_limits(
        options
            .terminal_env
            .map(|terminal| terminal.output.clone())
            .unwrap_or_default(),
    );
    // The task list lives in the history, so resuming a session keeps it.
    let mut todo = TodoStore::from_history(&history.messages);
    let saved_prompt = history.system_prompt.as_deref();
    let mut system_prompt = match options.system_prompt_override {
        Some(prompt) => prompt.to_owned(),
        None => primary.system_prompt(saved_prompt),
    };
    let mcp_instructions = options
        .mcp
        .map(McpClients::server_instructions)
        .unwrap_or_default();
    let wire_prompt = |base: &str| match options.system_prompt_override {
        Some(_) => base.to_owned(),
        None => {
            let prompt = apply_ephemeral_prompt(base, options.ephemeral_system_prompt);
            apply_mcp_instructions(&prompt, &mcp_instructions)
        }
    };
    let (mut messages, original) = match &history.compaction {
        Some(compaction) => (compaction.replay(&history.messages), Some(history.messages)),
        None => (history.messages, None),
    };
    messages.insert(
        0,
        json!({"role": "system", "content": wire_prompt(&system_prompt)}),
    );
    let first_new_message = messages.len();
    let question = if options.user_images.is_empty() {
        query.to_owned()
    } else {
        with_image_note(query, options.user_images.len())
    };
    messages.push(json!({"role": "user", "content": question}));
    if let Some(unfinished) = options.unfinished {
        unfinished.begin(&primary.model, &system_prompt);
    }
    let keep = |messages: &[Value]| {
        if let Some(unfinished) = options.unfinished {
            unfinished.record(&messages[first_new_message..]);
        }
    };
    // What each request carries. It starts as the conversation and differs from it only after a
    // mid-turn compression, which shortens this copy and never the conversation that is saved.
    let mut sent = messages.clone();
    if !options.user_images.is_empty() {
        let mut parts = Vec::with_capacity(options.user_images.len() + 1);
        if !query.trim().is_empty() {
            parts.push(json!({"type": "text", "text": query}));
        }
        parts.extend(options.user_images.iter().cloned());
        sent[first_new_message]["content"] = Value::Array(parts);
    }
    let max_side = options
        .vision
        .map_or(crate::image_fit::MAX_SIDE, |vision| vision.max_side);
    fit_image_sizes(&mut sent, max_side);
    let mut squeezes = 0usize;
    // Compressions for a limit on messages are counted apart, and only those that freed little.
    let mut tight_squeezes = 0usize;
    let mut squeezed_once = false;
    let local_guard = Mutex::new(CompactionGuard::new());
    let guard = options.compaction_guard.unwrap_or(&local_guard);
    // `compression.max_attempts`: how often this turn may compress its own earlier steps.
    let max_squeezes = options.compression.map_or(3, CompactionSettings::attempts);
    let mut env = ToolEnv::from_options(&options);
    env.skill_desc_limit = history.skills.desc_limit();
    let mut tools = tools::offered_schemas(&env);
    tools.extend(tools::offered_mcp_schemas(&env));
    tools::sort_by_name(&mut tools);
    tools::append_bridge(&env, &mut tools);
    let mut memory_turn = MemoryTurn::default();
    let mut stall_tracker = crate::stall_guards::StallGuardTracker::new();
    let mut stall_continuations = 0usize;
    let mut unusable = 0usize;
    let mut usage = (0u64, 0u64);
    let (mut cached, mut requests) = (0u64, 0u64);
    let mut quiet_steps = 0usize;
    let mut block_refusals = 0;
    let mut last_context = (0u64, false);
    let mut density = history.density;
    let mut approve_dyn =
        |request: ApprovalRequest| -> tools::BoxFuture<'static, ApprovalDecision> {
            Box::pin(approve(request))
        };
    let mut route = primary;
    let mut fallback_routes = fallbacks.iter();
    macro_rules! fail {
        ($error:expr) => {{
            let error = $error;
            messages.push(json!({"role": "assistant", "content": FAILED_TURN_REPLY}));
            let appended = messages.split_off(first_new_message);
            messages.remove(0);
            *failed = Some(CompletedTurn {
                model: route.model.clone(),
                final_response: String::new(),
                system_prompt,
                replayed_history: original.unwrap_or(messages),
                messages: appended,
                compaction: history.compaction,
                input_tokens: usage.0,
                output_tokens: usage.1,
                cached_tokens: cached,
                requests,
                context_tokens: last_context.0,
                context_estimated: last_context.1,
            });
            return Err(error);
        }};
    }
    let cancel = options.cancel_flag;
    let stopped = || cancel.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::SeqCst));
    // The turn was stopped after the model had written `$text` of its reply.
    macro_rules! interrupt {
        ($text:expr) => {{
            let text: String = $text;
            let stored = if text.trim().is_empty() {
                INTERRUPTED_REPLY.to_owned()
            } else {
                redact_assistant_reply(&text, options.keep_phone_numbers)
            };
            messages.push(json!({"role": "assistant", "content": stored}));
            if let Some(journal) = options.journal {
                journal.record_for(options.child, "interrupted", json!({"content": stored}));
            }
            let appended = messages.split_off(first_new_message);
            messages.remove(0);
            return Ok(TurnOutcome::Interrupted(CompletedTurn {
                model: route.model.clone(),
                final_response: text,
                system_prompt,
                replayed_history: original.unwrap_or(messages),
                messages: appended,
                compaction: history.compaction,
                input_tokens: usage.0,
                output_tokens: usage.1,
                cached_tokens: cached,
                requests,
                context_tokens: last_context.0,
                context_estimated: last_context.1,
            }));
        }};
    }
    for _ in 0..options.max_turns {
        keep(&messages);
        if stopped() {
            interrupt!(String::new());
        }
        // Not before the first step: a turn that starts over would lose it.
        let begun = messages.len() > first_new_message + 1;
        if let Some(queue) = options.user_queue.filter(|_| begun) {
            let written = std::mem::take(&mut *queue.lock().unwrap_or_else(|p| p.into_inner()));
            for text in written {
                on_event(TurnEvent::UserMessage(&text));
                let message = json!({"role": "user", "content": text});
                sent.push(message.clone());
                messages.push(message);
            }
            keep(&messages);
        }
        let mut interruptions = 0;
        let mut stripped_images_this_step = false;
        let mut pending_image_omission: Option<(bool, String)> = None;
        let mut thoughts = String::new();
        let mut seal;
        let result = loop {
            thoughts.clear();
            if stopped() {
                interrupt!(String::new());
            }
            // Before the request goes out: once the steps of this turn have outgrown the threshold,
            // replace the early ones with a summary instead of waiting for the provider to refuse.
            let rows = sent.len() + options.prefill.map_or(0, <[Value]>::len);
            let limit = route.message_limit();
            let too_many = options
                .compression
                .and_then(|s| s.for_message_limit(rows, limit));
            let attempts_left = if too_many.is_some() {
                tight_squeezes < max_squeezes
            } else {
                squeezes < max_squeezes
            };
            if attempts_left && lock_unpoisoned(guard).check_blocked(false).is_none() {
                if let Some(settings) = too_many.as_ref().or(options.compression.filter(|s| {
                    let bytes = messages_bytes(&sent) + messages_bytes(&tools);
                    s.enabled() && s.over_threshold(density.scale(bytes))
                })) {
                    let summarizer = options.summarizer;
                    let squeezed = until_cancelled(
                        cancel,
                        squeeze_turn(
                            settings,
                            summarizer.unwrap_or(route),
                            summarizer.is_some(),
                            &mut sent,
                            &tools,
                            first_new_message,
                            squeezed_once || original.is_some(),
                            density,
                            guard,
                            options.profile,
                        ),
                    )
                    .await;
                    let Some(squeezed) = squeezed else {
                        interrupt!(String::new());
                    };
                    if squeezed {
                        squeezed_once = true;
                        if too_many.is_none() {
                            squeezes += 1;
                        } else if !made_room(rows, &sent, limit) {
                            tight_squeezes += 1;
                        }
                        on_event(TurnEvent::ContextSqueezed);
                    }
                }
            }
            route.fit_images(&mut sent);
            let model_unsupported_images = model_rejects_images(options.state_scope, route);
            let strip_for_route = stripped_images_this_step || model_unsupported_images;
            let stripped_copy = if strip_for_route && messages_have_image_url(&sent) {
                let note_unsupported = model_unsupported_images
                    || pending_image_omission
                        .as_ref()
                        .is_some_and(|(permanent, _)| *permanent);
                let mut copy = sent.clone();
                strip_images_from_messages(&mut copy, &route.model, note_unsupported);
                Some(copy)
            } else {
                None
            };
            let wire_messages = stripped_copy.as_deref().unwrap_or(&sent);
            let mut request = chat_request(
                &route.model,
                wire_messages,
                &tools,
                options.prefill.unwrap_or(&[]),
            );
            let reasoning_sent = replay_reasoning(
                &mut request,
                route.reasoning_field(),
                route.needs_reasoning(),
            );
            let reader = route.blocks_reader();
            let (blocks_sent, after) = reasoning_blocks::place(&mut request, reader.as_ref());
            seal = reader.map(|reader| (reader, after));
            if let Some(journal) = options.journal {
                journal.record_for(options.child, "request", json!({"body": request}));
            }
            let mut emitted_text = false;
            let mut partial = String::new();
            let completion = until_cancelled(
                cancel,
                route
                    .provider
                    .complete_stream(&request, |delta| match delta {
                        crate::providers::StreamDelta::Text(text) => {
                            emitted_text |= !text.is_empty();
                            if cancel.is_some() {
                                partial.push_str(text);
                            }
                            on_event(TurnEvent::Text(text));
                        }
                        crate::providers::StreamDelta::Reasoning(thought) => {
                            if !thought.is_empty() {
                                thoughts.push_str(thought);
                                on_event(TurnEvent::Reasoning(thought));
                            }
                        }
                        crate::providers::StreamDelta::ToolCallProgress { name, args_bytes } => {
                            if !name.is_empty() {
                                on_event(TurnEvent::ToolCallProgress { name, args_bytes });
                            }
                        }
                    }),
            )
            .await;
            let Some(result) = completion else {
                interrupt!(partial);
            };
            match result {
                Ok(result) => {
                    requests += 1;
                    if result.reasoning_field.is_some() {
                        route.remember_reasoning_field(result.reasoning_field);
                    }
                    if let Some(reported) = result.usage {
                        cached += reported.cached_tokens;
                        usage.0 += reported.input_tokens;
                        usage.1 += reported.output_tokens;
                        if reported.input_tokens > 0 {
                            last_context = (reported.input_tokens, false);
                            let bytes = messages_bytes(&sent) + messages_bytes(&tools);
                            density = TokenDensity::measured(bytes, reported.input_tokens);
                            if let Some(id) = options.session_id {
                                density.remember(id);
                            }
                        } else {
                            let est = ((messages_bytes(&sent) + messages_bytes(&tools)) / 4) as u64;
                            last_context = (est, true);
                        }
                    } else {
                        let est = ((messages_bytes(&sent) + messages_bytes(&tools)) / 4) as u64;
                        last_context = (est, true);
                    }
                    on_event(TurnEvent::ContextUsage {
                        prompt_tokens: last_context.0,
                        estimated: last_context.1,
                    });
                    if let Some(journal) = options.journal {
                        journal.record_for(
                            options.child,
                            "response",
                            json!({
                                "content": result.content,
                                "finish_reason": result.finish_reason,
                                "usage": result.usage.map(|usage| json!({
                                    "input_tokens": usage.input_tokens,
                                    "output_tokens": usage.output_tokens,
                                    "cached_tokens": usage.cached_tokens,
                                })),
                                "tool_calls": result.tool_calls.iter().map(|call| json!({
                                    "id": call.id, "name": call.name, "arguments": call.arguments
                                })).collect::<Vec<_>>(),
                            }),
                        );
                    }
                    if let Some((permanent, reason)) = pending_image_omission.take() {
                        if permanent {
                            remember_image_rejecting_model(options.state_scope, route);
                        }
                        on_event(TurnEvent::ImagesOmitted {
                            model: &route.model,
                            permanent,
                            reason: &reason,
                        });
                    }
                    break result;
                }
                Err(error) => {
                    if let Some(journal) = options.journal {
                        journal.record_for(
                            options.child,
                            "provider_error",
                            json!({"error": format!("{error:?}")}),
                        );
                    }
                    if blocks_sent && !emitted_text && refuses_blocks(&error) {
                        // Something before the blocks has changed, or the key has. Once more, and
                        // the model works without them.
                        block_refusals += 1;
                        if block_refusals > 1 {
                            route.remember_reasoning_field(None);
                        }
                        drop_blocks(&mut sent);
                        drop_blocks(&mut messages);
                        continue;
                    }
                    if reasoning_sent && !emitted_text && refuses_reasoning(&error) {
                        route.remember_reasoning_field(None);
                        continue;
                    }
                    let rows = sent.len() + options.prefill.map_or(0, <[Value]>::len);
                    let mut limit = None;
                    if let ProviderError::ContextOverflow {
                        max_messages: Some(most),
                    } = error
                    {
                        // The provider may count otherwise, but this many were too many.
                        let most = most.min(rows - 1).max(1);
                        route.remember_message_limit(most);
                        limit = Some(most);
                    }
                    let attempts_left = if limit.is_some() {
                        tight_squeezes < max_squeezes
                    } else {
                        squeezes < max_squeezes
                    };
                    // "Payload Too Large": the pictures weigh the most, and then the conversation.
                    let too_heavy = matches!(error, ProviderError::HttpStatus(413, _));
                    if too_heavy && !emitted_text {
                        let half = tool_image_bytes(&sent) / 2;
                        if drop_old_tool_images(&mut sent, half) {
                            continue;
                        }
                    }
                    if (too_heavy || matches!(error, ProviderError::ContextOverflow { .. }))
                        && !emitted_text
                        && attempts_left
                        && lock_unpoisoned(guard).check_blocked(true).is_none()
                    {
                        if let Some(settings) = options.compression.and_then(|s| {
                            s.for_message_limit(rows, limit).or_else(|| s.for_manual())
                        }) {
                            let summarizer = options.summarizer;
                            let squeezed = until_cancelled(
                                cancel,
                                squeeze_turn(
                                    &settings,
                                    summarizer.unwrap_or(route),
                                    summarizer.is_some(),
                                    &mut sent,
                                    &tools,
                                    first_new_message,
                                    squeezed_once || original.is_some(),
                                    density,
                                    guard,
                                    options.profile,
                                ),
                            )
                            .await;
                            let Some(squeezed) = squeezed else {
                                interrupt!(String::new());
                            };
                            if squeezed {
                                squeezed_once = true;
                                if limit.is_none() {
                                    squeezes += 1;
                                } else if !made_room(rows, &sent, limit) {
                                    tight_squeezes += 1;
                                }
                                on_event(TurnEvent::ContextSqueezed);
                                continue;
                            }
                        }
                    }
                    if let Some(most) = error.too_many_images().filter(|_| !emitted_text) {
                        let images: usize = sent.iter().map(count_images).sum();
                        if images > 1 && !stripped_images_this_step {
                            // The provider may count otherwise, but this many were too many.
                            let limit = most.unwrap_or(images / 2).min(images - 1);
                            if most.is_some() {
                                route.remember_image_limit(limit);
                            }
                            drop_old_images(&mut sent, limit);
                            continue;
                        }
                    }
                    if !emitted_text
                        && !stripped_images_this_step
                        && is_possible_image_rejection(&error)
                        && messages_have_image_url(&sent)
                    {
                        let permanent =
                            matches!(error, ProviderError::ImageInputUnsupported { .. });
                        // Perhaps there are only too many of them.
                        let half = tool_image_bytes(&sent) / 2;
                        if !permanent && drop_old_tool_images(&mut sent, half) {
                            continue;
                        }
                        let reason = error.short_reason();
                        stripped_images_this_step = true;
                        pending_image_omission = Some((permanent, reason));
                        continue;
                    }
                    let next = if emitted_text || !error.allows_fallback() {
                        None
                    } else {
                        fallback_routes.next()
                    };
                    let Some(next) = next else {
                        // One broken connection must not cost the work of the whole turn.
                        if !error.is_interrupted() || interruptions == MAX_INTERRUPTIONS {
                            fail!(TurnError::Provider(error));
                        }
                        interruptions += 1;
                        let pause = std::time::Duration::from_secs(interruptions);
                        if until_cancelled(cancel, tokio::time::sleep(pause))
                            .await
                            .is_none()
                        {
                            interrupt!(partial);
                        }
                        if emitted_text {
                            // The answer starts over below the part that was already shown.
                            on_event(TurnEvent::Text("\n\n"));
                        }
                        continue;
                    };
                    let reason = error.short_reason();
                    route = next;
                    stripped_images_this_step = false;
                    pending_image_omission = None;
                    if options.system_prompt_override.is_none() {
                        system_prompt = route.system_prompt(saved_prompt);
                    }
                    messages[0] = json!({"role": "system", "content": wire_prompt(&system_prompt)});
                    sent[0] = messages[0].clone();
                    on_event(TurnEvent::Fallback {
                        model: &route.model,
                        reason: &reason,
                    });
                }
            }
        };
        match result.finish_reason.as_deref() {
            Some("stop") if result.tool_calls.is_empty() => {
                // What is stored is scrubbed like the reference's stored reply; the text the person
                // saw (and a subagent's summary) is the model's own.
                let stored = redact_assistant_reply(&result.content, options.keep_phone_numbers);
                if options.stall_guards
                    && stall_continuations < crate::stall_guards::MAX_STALL_CONTINUATIONS
                {
                    let stripped = crate::stall_guards::strip_think_blocks(&result.content);
                    let ack_mode = options.intent_ack_continuation.resolve(
                        &route.model,
                        matches!(route.provider, Provider::Responses(_)),
                    );
                    let has_tool_work =
                        crate::stall_guards::tool_results_since_last_user(&sent) > 0;
                    let stall_continue = !tools.is_empty()
                        && (crate::stall_guards::trailing_continue_intent(&stripped)
                            || (has_tool_work
                                && crate::stall_guards::trailing_tool_lead_in(&stripped)));
                    let degenerate = !stall_continue
                        && ack_mode != "off"
                        && has_tool_work
                        && crate::stall_guards::looks_like_degenerate_final(&stripped, query);
                    if stall_continue || degenerate {
                        stall_continuations += 1;
                        let interim = json!({"role": "assistant", "content": stored});
                        let nudge = json!({
                            "role": "user",
                            "content": if stall_continue {
                                crate::stall_guards::CONTINUE_INTENT_NUDGE
                            } else {
                                crate::stall_guards::DEGENERATE_FINAL_NUDGE
                            }
                        });
                        sent.push(interim.clone());
                        messages.push(interim);
                        sent.push(nudge.clone());
                        messages.push(nudge);
                        continue;
                    }
                }
                messages.push(json!({"role": "assistant", "content": stored}));
                keep(&messages);
                let appended = messages.split_off(first_new_message);
                messages.remove(0);
                return Ok(TurnOutcome::Completed(CompletedTurn {
                    model: route.model.clone(),
                    final_response: result.content,
                    system_prompt,
                    replayed_history: original.unwrap_or(messages),
                    messages: appended,
                    compaction: history.compaction,
                    input_tokens: usage.0,
                    output_tokens: usage.1,
                    cached_tokens: cached,
                    requests,
                    context_tokens: last_context.0,
                    context_estimated: last_context.1,
                }));
            }
            Some("length") if result.tool_calls.is_empty() && !result.content.trim().is_empty() => {
                // Save output-token-truncated replies instead of discarding the entire turn on resume.
                let stored = redact_assistant_reply(&result.content, options.keep_phone_numbers);
                if options.stall_guards
                    && stall_continuations < crate::stall_guards::MAX_STALL_CONTINUATIONS
                    && !tools.is_empty()
                {
                    let stripped = crate::stall_guards::strip_think_blocks(&result.content);
                    let has_tool_work =
                        crate::stall_guards::tool_results_since_last_user(&sent) > 0;
                    if crate::stall_guards::trailing_continue_intent(&stripped)
                        || (has_tool_work && crate::stall_guards::trailing_tool_lead_in(&stripped))
                    {
                        stall_continuations += 1;
                        let interim = json!({"role": "assistant", "content": stored});
                        let nudge = json!({
                            "role": "user",
                            "content": crate::stall_guards::CONTINUE_INTENT_NUDGE
                        });
                        sent.push(interim.clone());
                        messages.push(interim);
                        sent.push(nudge.clone());
                        messages.push(nudge);
                        continue;
                    }
                }
                on_event(TurnEvent::OutputTruncated);
                messages.push(json!({"role": "assistant", "content": stored}));
                keep(&messages);
                let appended = messages.split_off(first_new_message);
                messages.remove(0);
                return Ok(TurnOutcome::Completed(CompletedTurn {
                    model: route.model.clone(),
                    final_response: result.content,
                    system_prompt,
                    replayed_history: original.unwrap_or(messages),
                    messages: appended,
                    compaction: history.compaction,
                    input_tokens: usage.0,
                    output_tokens: usage.1,
                    cached_tokens: cached,
                    requests,
                    context_tokens: last_context.0,
                    context_estimated: last_context.1,
                }));
            }
            // Some servers end an answer with tool calls with "stop".
            Some("tool_calls" | "stop") if !result.tool_calls.is_empty() => unusable = 0,
            reason => {
                // One bad answer must not cost the work of the whole turn.
                unusable += 1;
                if unusable > MAX_UNUSABLE_ANSWERS {
                    fail!(TurnError::InvalidCompletion(unusable_answer(&result)));
                }
                if reason == Some("length") {
                    let said = if result.content.trim().is_empty() {
                        "[The reply was cut off.]".to_owned()
                    } else {
                        redact_assistant_reply(&result.content, options.keep_phone_numbers)
                    };
                    let interim = json!({"role": "assistant", "content": said});
                    let nudge = json!({"role": "user", "content": cut_answer_nudge(&result)});
                    for message in [interim, nudge] {
                        sent.push(message.clone());
                        messages.push(message);
                    }
                }
                continue;
            }
        }
        let calls: Vec<Value> = result
            .tool_calls
            .iter()
            .map(|call| {
                json!({
                    "id": call.id,
                    "type": "function",
                    "function": {"name": call.name, "arguments": call.arguments}
                })
            })
            .collect();
        let content = (!result.content.is_empty())
            .then(|| redact_assistant_reply(&result.content, options.keep_phone_numbers));
        let mut assistant = json!({"role": "assistant", "content": content, "tool_calls": calls});
        if route.reasoning_field().is_some() && !thoughts.trim().is_empty() {
            assistant[REASONING] =
                redact_assistant_reply(&thoughts, options.keep_phone_numbers).into();
        }
        if let Some((reader, after)) = seal.filter(|_| !result.reasoning_blocks.is_empty()) {
            // A block cannot be changed, so one that shows a secret is not kept at all.
            let shown = reasoning_blocks::readable(&result.reasoning_blocks);
            if redact_assistant_reply(&shown, options.keep_phone_numbers) == shown {
                assistant[BLOCKS] =
                    reasoning_blocks::sealed(result.reasoning_blocks, &reader, &after);
            }
        }
        sent.push(assistant.clone());
        messages.push(assistant);
        keep(&messages);
        let mut attached_images: Vec<Value> = Vec::new();
        for call in result.tool_calls {
            // Every call needs a result, or the stored conversation could not be sent again.
            if stopped() {
                let content = interrupted_tool_result(&call.name, false);
                messages.push(json!({"role": "tool", "tool_call_id": call.id, "content": content}));
                continue;
            }
            // The bridge answers searches and descriptions itself and hands a call back as the
            // real tool, which every later step then sees by its own name.
            let (name, arguments, bridged) =
                match tool_search::dispatch(&env, &call.name, &call.arguments) {
                    Some(tool_search::Bridged::Call { name, arguments }) => (name, arguments, None),
                    Some(tool_search::Bridged::Done(answer)) => {
                        (call.name.clone(), call.arguments.clone(), Some(answer))
                    }
                    None => (call.name.clone(), call.arguments.clone(), None),
                };
            let through_bridge = name != call.name;
            let start_detail = summarize_tool_args(&name, &arguments, options.keep_phone_numbers);
            on_event(TurnEvent::ToolStarted {
                name: &name,
                call_id: &call.id,
                detail: start_detail.as_deref(),
            });
            let started = std::time::Instant::now();
            let mcp_tool = match options.mcp {
                Some(mcp) if name.starts_with("mcp__") => mcp.owns(&name).then_some(()),
                _ => None,
            };
            let mut tool_media_paths: Vec<std::path::PathBuf> = Vec::new();
            let running = async {
                if let Some(answer) = bridged {
                    answer
                } else if mcp_tool.is_some() {
                    match options.mcp {
                        Some(mcp) => {
                            let mut blocked: Option<Value> = None;
                            if let Some((server, read_only, mode)) = mcp.tool_meta(&name) {
                                let needs_approval =
                                    matches!(mode, crate::mcp::McpApprovalMode::Ask)
                                        || (matches!(mode, crate::mcp::McpApprovalMode::Writes)
                                            && !read_only);
                                if needs_approval {
                                    let preview = crate::redact::redact_derived_text(&arguments);
                                    let req = ApprovalRequest {
                                        target: name.clone(),
                                        content: preview,
                                        action: ApprovalAction::McpCall,
                                        timeout_secs: options.approval_timeout_secs.unwrap_or(300),
                                        argv: None,
                                    };
                                    let verdict = options
                                        .approval_policy
                                        .map_or(crate::approval_policy::Verdict::Ask, |p| {
                                            p.decide(&req)
                                        });
                                    match verdict {
                                        crate::approval_policy::Verdict::Allow => {}
                                        crate::approval_policy::Verdict::Deny => {
                                            blocked = Some(json!({
                                                "error": format!(
                                                    "MCP tool '{name}' on server '{server}' was denied by approval policy."
                                                )
                                            }));
                                        }
                                        crate::approval_policy::Verdict::Ask => {
                                            if options.approval_timeout_secs.is_none() {
                                                blocked = Some(json!({
                                                    "error": format!(
                                                        "MCP tool '{name}' on server '{server}' requires interactive approval, which is unavailable in this mode."
                                                    )
                                                }));
                                            } else {
                                                match (approve_dyn)(req).await {
                                                    ApprovalDecision::Approved => {}
                                                    ApprovalDecision::TimedOut => {
                                                        blocked = Some(json!({
                                                            "error": format!(
                                                                "Approval timed out for MCP tool '{name}' on server '{server}'."
                                                            )
                                                        }));
                                                    }
                                                    ApprovalDecision::Unavailable => {
                                                        blocked = Some(json!({
                                                            "error": format!(
                                                                "Approval is unavailable for MCP tool '{name}' on server '{server}'."
                                                            )
                                                        }));
                                                    }
                                                    ApprovalDecision::Denied
                                                    | ApprovalDecision::Answered(_) => {
                                                        blocked = Some(json!({
                                                            "error": format!(
                                                                "User denied execution of MCP tool '{name}' on server '{server}'."
                                                            )
                                                        }));
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            if let Some(error) = blocked {
                                error
                            } else {
                                let (out_tx, mut out_rx) =
                                    tokio::sync::mpsc::unbounded_channel::<String>();
                                let (sampling_tx, mut sampling_rx) =
                                    tokio::sync::mpsc::unbounded_channel::<(
                                        Value,
                                        tokio::sync::oneshot::Sender<Result<Value, String>>,
                                    )>();
                                let (elicit_tx, mut elicit_rx) =
                                    tokio::sync::mpsc::unbounded_channel::<(
                                        Value,
                                        tokio::sync::oneshot::Sender<Result<Value, String>>,
                                    )>();
                                let sampling_cfg = mcp.sampling_config(&name);
                                let callbacks = crate::mcp::McpCallCallbacks::new(
                                    Some(out_tx),
                                    Some(sampling_tx),
                                    Some(elicit_tx),
                                );
                                let mut call_fut = std::pin::pin!(mcp
                                    .call_with_callbacks_and_media(
                                        &name, &arguments, &call.id, callbacks,
                                    ));
                                let (out, media_paths) = loop {
                                    tokio::select! {
                                        biased;
                                        Some(chunk) = out_rx.recv() => {
                                            if !chunk.is_empty() {
                                                on_event(TurnEvent::ToolOutput {
                                                    name: &name,
                                                    text: &chunk,
                                                });
                                            }
                                        }
                                        Some((params, reply_tx)) = sampling_rx.recv() => {
                                            let res = handle_mcp_sampling(params, route, &sampling_cfg).await;
                                            let _ = reply_tx.send(res);
                                        }
                                        Some((params, reply_tx)) = elicit_rx.recv() => {
                                            let res = handle_mcp_elicitation(
                                                &name,
                                                params,
                                                &options,
                                                &mut approve_dyn,
                                            ).await;
                                            let _ = reply_tx.send(res);
                                        }
                                        res = &mut call_fut => break res,
                                    }
                                };
                                while let Ok(chunk) = out_rx.try_recv() {
                                    if !chunk.is_empty() {
                                        on_event(TurnEvent::ToolOutput {
                                            name: &name,
                                            text: &chunk,
                                        });
                                    }
                                }
                                tool_media_paths = media_paths;
                                out
                            }
                        }
                        None => json!({"error": format!("Unknown tool: {name}")}),
                    }
                } else if let Some(tool) = if through_bridge {
                    tools::find_deferred(&name, options.tools)
                } else {
                    tools::find(&name, options.tools)
                } {
                    let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
                    let mut context = ToolContext {
                        options: &options,
                        skills: &history.skills,
                        files: &mut files,
                        memory_turn: &mut memory_turn,
                        todo: &mut todo,
                        approve: &mut approve_dyn,
                        route,
                        fallbacks,
                        tool_output: Some(out_tx),
                    };
                    let out = {
                        let mut call_fut = std::pin::pin!(tool.call(&mut context, &arguments));
                        loop {
                            tokio::select! {
                                biased;
                                Some(chunk) = out_rx.recv() => {
                                    if !chunk.is_empty() {
                                        on_event(TurnEvent::ToolOutput {
                                            name: &name,
                                            text: &chunk,
                                        });
                                    }
                                }
                                res = &mut call_fut => break res,
                            }
                        }
                    };
                    drop(context);
                    while let Ok(chunk) = out_rx.try_recv() {
                        if !chunk.is_empty() {
                            on_event(TurnEvent::ToolOutput {
                                name: &name,
                                text: &chunk,
                            });
                        }
                    }
                    out
                } else {
                    // A tool the toolset configuration does not allow is unknown, whatever the model sends.
                    json!({"error": format!("Unknown tool: {name}")})
                }
            };
            let output = match until_cancelled(cancel, running).await {
                Some(output) => output,
                None => json!({
                    "error": interrupted_tool_result(&name, true),
                    "status": "cancelled",
                }),
            };
            let suppress_images =
                options.image_input_mode_text || model_rejects_images(options.state_scope, route);
            if !suppress_images && !tool_media_paths.is_empty() {
                for path in tool_media_paths.iter().take(MAX_MCP_MULTIMODAL_IMAGES) {
                    if let Some(img) = build_mcp_multimodal_image(&name, path) {
                        attached_images.push(img);
                    }
                }
            }
            // Strip internal multimodal image envelopes before persisting or feeding tool JSON,
            // and attach the images natively as a follow-up multimodal user turn on `sent` unless
            // `agent.image_input_mode == "text"` or this model previously rejected `image_url`.
            let output = match output {
                Value::Object(mut map) => {
                    if let Some(Value::Array(imgs)) = map.remove("_hermes_multimodal_images") {
                        if !suppress_images {
                            attached_images.extend(imgs);
                        }
                    }
                    Value::Object(map)
                }
                other => other,
            };
            // A tool may answer with ready-made text, such as the web tools' indented JSON.
            // Strip Unicode TAG injection carriers and bidi overrides from tool results while
            // preserving ZWNJ/ZWJ/LRM/RLM/ZWSP/BOM so `read_file` -> `patch` keeps scripts intact.
            let (content, structured) = match output {
                Value::String(text) => {
                    let text =
                        crate::unicode_sanitize::strip_tags_and_bidi_overrides(&text).into_owned();
                    let parsed = serde_json::from_str::<Value>(&text).unwrap_or(Value::Null);
                    (text, parsed)
                }
                mut other => {
                    crate::unicode_sanitize::strip_tags_and_bidi_overrides_in_json(&mut other);
                    (other.to_string(), other)
                }
            };
            let succeeded = structured.get("error").is_none_or(Value::is_null)
                && structured["success"].as_bool() != Some(false)
                && (name != TERMINAL || structured["exit_code"].as_i64() == Some(0));
            let elapsed = started.elapsed();
            if let Some(journal) = options.journal {
                journal.record_for(
                    options.child,
                    "tool",
                    json!({
                        "id": call.id, "name": name, "via": call.name, "arguments": arguments,
                        "output": content, "succeeded": succeeded,
                        "millis": elapsed.as_millis() as u64,
                    }),
                );
            }
            let mut content = if options.stall_guards {
                stall_tracker.apply(&name, &arguments, content, &call.id, !succeeded)
            } else {
                content
            };
            if let Some(queue) = options.steer_queue {
                let pending: Vec<String> = {
                    let mut guard = queue.lock().unwrap_or_else(|p| p.into_inner());
                    std::mem::take(&mut *guard)
                };
                if !pending.is_empty() {
                    content.push_str("\n\n[Supervisor guidance]: ");
                    content.push_str(&pending.join("\n"));
                }
            }
            let tool_message = json!({"role": "tool", "tool_call_id": call.id, "content": content});
            sent.push(tool_message.clone());
            messages.push(tool_message);
            keep(&messages);
            for media_path in &tool_media_paths {
                let path_str = media_path.to_string_lossy();
                if !path_str.is_empty() {
                    on_event(TurnEvent::ToolMedia {
                        name: &name,
                        path: &path_str,
                    });
                }
            }
            let finish_summary =
                summarize_tool_result(&name, &structured, succeeded, options.keep_phone_numbers);
            on_event(TurnEvent::ToolFinished {
                name: &name,
                call_id: &call.id,
                succeeded,
                summary: finish_summary.as_deref(),
                duration: elapsed,
            });
        }
        if options.child.is_none() && options.stall_guards {
            quiet_steps = if result.content.trim().is_empty() {
                quiet_steps + 1
            } else {
                0
            };
            if quiet_steps == crate::stall_guards::QUIET_STEPS {
                quiet_steps = 0;
                for list in [&mut sent, &mut messages] {
                    if let Some(last) = list.last_mut().filter(|m| m["role"] == "tool") {
                        if let Some(content) = last["content"].as_str() {
                            last["content"] =
                                json!(format!("{content}{}", crate::stall_guards::QUIET_NUDGE));
                        }
                    }
                }
            }
        }
        if options.child.is_none() {
            if let Some(reports) = crate::background::take_reports(options.state_key()) {
                let block = format!("\n\n{reports}");
                if let Some(last_tool) = sent.iter_mut().rev().find(|m| m["role"] == "tool") {
                    if let Some(prev) = last_tool["content"].as_str() {
                        last_tool["content"] = json!(format!("{prev}{block}"));
                    }
                }
                if let Some(last_tool) = messages.iter_mut().rev().find(|m| m["role"] == "tool") {
                    if let Some(prev) = last_tool["content"].as_str() {
                        last_tool["content"] = json!(format!("{prev}{block}"));
                    }
                }
            }
        }
        if !attached_images.is_empty() {
            let mut parts: Vec<Value> = Vec::new();
            let mut labels: Vec<String> = Vec::new();
            for img in &attached_images {
                if let Some(label) = img.get("label").and_then(Value::as_str) {
                    if !label.is_empty() {
                        labels.push(label.to_owned());
                    }
                }
            }
            let caption = if labels.is_empty() {
                format!("{TOOL_IMAGES_CAPTION}:")
            } else {
                format!("{TOOL_IMAGES_CAPTION} ({}):", labels.join("; "))
            };
            parts.push(json!({"type": "text", "text": caption}));
            for img in &attached_images {
                if let Some(url) = img.get("data_url").and_then(Value::as_str) {
                    let mut image_url = json!({"url": url});
                    if let Some(detail) = img
                        .get("detail")
                        .and_then(Value::as_str)
                        .filter(|d| !d.is_empty())
                    {
                        image_url["detail"] = json!(detail);
                    }
                    parts.push(json!({"type": "image_url", "image_url": image_url}));
                }
            }
            if parts.len() > 1 {
                sent.push(json!({"role": "user", "content": parts}));
                let shown = sent.len() - 1;
                fit_image_sizes(&mut sent[shown..], max_side);
                // Down to a half at once: each removal makes the server read the conversation anew.
                if tool_image_bytes(&sent) > MAX_TOOL_IMAGE_BYTES {
                    drop_old_tool_images(&mut sent, MAX_TOOL_IMAGE_BYTES / 2);
                }
            }
        }
    }
    if stopped() {
        interrupt!(String::new());
    }
    on_event(TurnEvent::IterationLimit(options.max_turns));
    // H4: send the synthetic summary prompt to the provider without persisting it as a fake user
    // turn in `messages` / `state.db`.
    keep(&messages);
    sent.push(json!({"role": "user", "content": ITERATION_SUMMARY_REQUEST}));
    route.fit_images(&mut sent);
    let summary_stripped =
        if model_rejects_images(options.state_scope, route) && messages_have_image_url(&sent) {
            let mut copy = sent.clone();
            strip_images_from_messages(&mut copy, &route.model, true);
            Some(copy)
        } else {
            None
        };
    let summary_messages = summary_stripped.as_deref().unwrap_or(&sent);
    let mut request = chat_request(
        &route.model,
        summary_messages,
        &tools,
        options.prefill.unwrap_or(&[]),
    );
    replay_reasoning(
        &mut request,
        route.reasoning_field(),
        route.needs_reasoning(),
    );
    if !tools.is_empty() {
        request["tool_choice"] = json!("none");
    }
    // Keep the active route and tool definitions so the provider can reuse its prompt prefix.
    // Emit the summary only after verifying that the completion contains no tool calls.
    let reader = route.blocks_reader();
    let (blocks_sent, _) = reasoning_blocks::place(&mut request, reader.as_ref());
    let mut reply = until_cancelled(cancel, route.provider.complete(&request, |_| {})).await;
    if matches!(&reply, Some(Err(error)) if blocks_sent && refuses_blocks(error)) {
        reasoning_blocks::place(&mut request, None);
        reply = until_cancelled(cancel, route.provider.complete(&request, |_| {})).await;
    }
    let summary = match reply {
        Some(Ok(summary)) => summary,
        Some(Err(error)) => fail!(TurnError::Provider(error)),
        None => interrupt!(String::new()),
    };
    if !matches!(summary.finish_reason.as_deref(), Some("stop" | "length"))
        || !summary.tool_calls.is_empty()
        || summary.content.trim().is_empty()
    {
        fail!(TurnError::InvalidIterationSummary);
    }
    requests += 1;
    if let Some(u) = summary.usage {
        cached += u.cached_tokens;
        usage.0 = usage.0.saturating_add(u.input_tokens);
        usage.1 = usage.1.saturating_add(u.output_tokens);
        last_context = (u.input_tokens, false);
    }
    let scrubbed = redact_assistant_reply(&summary.content, options.keep_phone_numbers);
    messages.push(json!({"role": "assistant", "content": scrubbed}));
    on_event(TurnEvent::Text(&summary.content));
    let appended = messages.split_off(first_new_message);
    messages.remove(0);
    Ok(TurnOutcome::IterationLimit(CompletedTurn {
        model: route.model.clone(),
        final_response: summary.content,
        system_prompt,
        replayed_history: original.unwrap_or(messages),
        messages: appended,
        compaction: history.compaction,
        input_tokens: usage.0,
        output_tokens: usage.1,
        cached_tokens: cached,
        requests,
        context_tokens: last_context.0,
        context_estimated: last_context.1,
    }))
}

/// Whether a compression for the provider's `limit` on messages has freed enough of it to go on for
/// some steps. Such passes do not use up the attempts of the turn: a long turn needs many, and each
/// makes the request shorter by a quarter of the limit, so they cannot go round in circles.
fn made_room(rows: usize, sent: &[Value], limit: Option<usize>) -> bool {
    limit.is_some_and(|limit| rows.saturating_sub(sent.len()) >= limit.div_ceil(4).max(1))
}

/// Replace the early part of `sent` with a summary, over the span the reference's compressor would
/// pick for the whole request (head, token-budget tail, anchors; see `compaction_window`), as it does
/// when the request nears the threshold or the provider refuses it. When the span reaches the running
/// turn's own request, the request is restated after the summary so that it is not lost.
/// `false` when nothing can be replaced or the summary is no shorter than what it replaces.
#[allow(clippy::too_many_arguments)]
async fn squeeze_turn(
    settings: &CompactionSettings,
    route: &ModelRoute,
    own_route: bool,
    sent: &mut Vec<Value>,
    tools: &[Value],
    query_index: usize,
    after_pass: bool,
    density: TokenDensity,
    guard: &Mutex<CompactionGuard>,
    profile: Option<&Path>,
) -> bool {
    // Before the turn's first step there is nothing of this turn to replace: the history belongs to the
    // preflight pass (and, after a refusal, to the retry that compresses the saved history).
    // A history that is already compressed has no such retry.
    let first_step = sent.len() <= query_index + 1;
    if first_step && !(after_pass && settings.limits_messages()) {
        return false;
    }
    let Some(range) = settings.select_in_turn(sent, after_pass) else {
        return false;
    };
    let middle = &sent[range.clone()];
    let Some(request) = settings.request(&route.model, middle, None) else {
        lock_unpoisoned(guard).record_summary_failure(false);
        return false;
    };
    // A configured summary route carries its own body fields; the main route's are left out.
    let reply = if own_route {
        route.provider.complete(&request, |_| {}).await
    } else {
        route.provider.complete_plain(&request, |_| {}).await
    };
    let reply = match reply {
        Ok(reply) => reply,
        Err(error) => {
            lock_unpoisoned(guard).record_summary_failure(is_timeout_provider_error(&error));
            return false;
        }
    };
    if reply.finish_reason.as_deref() != Some("stop") || !reply.tool_calls.is_empty() {
        let truncated = reply.finish_reason.as_deref() == Some("length");
        lock_unpoisoned(guard).record_summary_failure(truncated);
        return false;
    }
    let head = &sent[..range.start];
    let tail = &sent[range.end..];
    let placement = plan_summary_placement(head, tail, range.start);
    let persisted = if placement.merge_into_tail && placement.merge_target_idx() < tail.len() {
        PersistedSummaryPlacement::MergedIntoTail {
            tail_index: placement.merge_target_idx(),
            summary_role: placement.summary_role,
            force_user_leading: placement.force_user_leading,
        }
    } else {
        PersistedSummaryPlacement::Standalone {
            role: placement.summary_role,
        }
    };
    let Some(base_compaction) = CompactedHistory::new(range.clone(), &reply.content, persisted)
    else {
        lock_unpoisoned(guard).record_summary_failure(false);
        return false;
    };
    let exclude_active = range
        .contains(&query_index)
        .then(|| query_index - range.start);
    let verbatim = build_verbatim_user_section(&sent[range.clone()], exclude_active);
    let archived = archive_compacted_tool_results(profile, &sent[range.clone()]);
    let active_request_suffix = if range.contains(&query_index) {
        // Keep the active turn's request unredacted here: when squeeze_turn compacts
        // query_index out of the tail, this suffix is the only copy of the current user
        // request the model sees for the remainder of the turn (matching Python keeping
        // the latest user message pinned in the tail).
        sent[query_index]["content"]
            .as_str()
            .map(|query| format!("\n\n[ACTIVE REQUEST, VERBATIM]\n{query}"))
    } else {
        None
    };
    let build_candidate = |summary_text: &str| {
        let mut candidate = sent[..range.start].to_vec();
        let mut tail_copy = sent[range.end..].to_vec();
        if placement.merge_into_tail && placement.merge_target_idx() < tail_copy.len() {
            merge_summary_into_tail_row(
                &mut tail_copy[placement.merge_target_idx()],
                summary_text,
                &placement,
            );
        } else {
            candidate.push(json!({"role": placement.summary_role, "content": summary_text}));
        }
        candidate.extend(tail_copy);
        candidate
    };
    let old_bytes = messages_bytes(sent);
    let mut full_text = base_compaction.summary.clone();
    full_text.push_str(&verbatim);
    full_text.push_str(&archived);
    if let Some(suffix) = &active_request_suffix {
        full_text.push_str(suffix);
    }
    let mut candidate = build_candidate(&full_text);
    let mut new_bytes = messages_bytes(&candidate);
    if new_bytes >= old_bytes && (!verbatim.is_empty() || !archived.is_empty()) {
        let mut plain_text = base_compaction.summary;
        if let Some(suffix) = &active_request_suffix {
            plain_text.push_str(suffix);
        }
        candidate = build_candidate(&plain_text);
        new_bytes = messages_bytes(&candidate);
    }
    // Fewer messages are what matters when the provider counts them.
    if new_bytes >= old_bytes && !(settings.limits_messages() && candidate.len() < sent.len()) {
        lock_unpoisoned(guard).record_ineffective();
        return false;
    }
    *sent = candidate;
    let still_over = settings.over_threshold(density.scale(new_bytes + messages_bytes(tools)));
    lock_unpoisoned(guard).record_success(still_over);
    true
}

fn lock_unpoisoned<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// A chat request. An empty `tools` array is omitted, since providers reject it.
/// The request body. `prefill` messages go right after the system prompt in what is sent, but
/// never into the conversation that is kept.
/// The field of an assistant message that holds the model's reasoning, as DeepSeek names it.
pub(crate) const REASONING: &str = "reasoning_content";

/// Put the reasoning of the earlier steps in the `field` that this model takes, or take it out for
/// one that takes none. Whoever `needs` it may refuse a step with calls that lacks the field.
/// Returns whether there is any reasoning in the request.
fn replay_reasoning(request: &mut Value, field: Option<&str>, needs: bool) -> bool {
    let mut any = false;
    for message in request["messages"].as_array_mut().into_iter().flatten() {
        let has_calls = message["role"] == "assistant" && message["tool_calls"].is_array();
        let Some(fields) = message.as_object_mut() else {
            continue;
        };
        let thought = fields.remove(REASONING);
        if let (Some(field), true) = (field, has_calls) {
            any |= thought.is_some();
            if let Some(thought) = thought.or_else(|| needs.then(|| "".into())) {
                fields.insert(field.to_owned(), thought);
            }
        }
    }
    any || (needs && field.is_some())
}

fn drop_blocks(messages: &mut [Value]) {
    for message in messages {
        if let Some(fields) = message.as_object_mut() {
            fields.remove(BLOCKS);
        }
    }
}

/// Whether the server cannot use the signed or encrypted reasoning in the request.
fn refuses_blocks(error: &ProviderError) -> bool {
    let message = match error {
        ProviderError::HttpStatus(400 | 422, message) => message,
        ProviderError::Upstream {
            message,
            rejected: true,
            ..
        } => message,
        _ => return false,
    };
    ["reasoning", "thinking", "signature", "encrypted"]
        .iter()
        .any(|word| message.contains(word))
}

/// Whether the server refuses the request because of the reasoning in it.
fn refuses_reasoning(error: &ProviderError) -> bool {
    let message = match error {
        ProviderError::HttpStatus(400 | 422, message) => message,
        ProviderError::Upstream {
            message,
            rejected: true,
            ..
        } => message,
        _ => return false,
    };
    // "The reasoning_content must be passed back" is the opposite complaint.
    message.contains("reasoning") && !message.contains("passed back")
}

fn chat_request(model: &str, messages: &[Value], tools: &[Value], prefill: &[Value]) -> Value {
    let mut sent: Vec<Value> = messages.to_vec();
    let at = usize::from(sent.first().is_some_and(|first| first["role"] == "system"));
    for (index, message) in prefill.iter().enumerate() {
        sent.insert(at + index, message.clone());
    }
    let mut request = json!({"model": model, "messages": sent});
    if !tools.is_empty() {
        request["tools"] = json!(tools);
    }
    request
}

fn prefix_bytes(system: &str, env: &ToolEnv) -> usize {
    let mut tools = tools::offered_schemas(env);
    tools::append_bridge(env, &mut tools);
    system.len() + messages_bytes(&tools)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use crate::file_tools::FileWorkspace;
    use serde_json::{json, Value};

    fn read_file(root: &Path, arguments: &str) -> Value {
        FileWorkspace::new(root, None).read(arguments)
    }

    #[test]
    fn file_content_is_masked_with_a_sentinel_that_cannot_be_written_back() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join(".netrc"),
            "machine example.test login alice password hunter2hunter2\n",
        )
        .unwrap();
        std::fs::write(
            directory.path().join("app.py"),
            "MAX_TOKENS=100\nKEY = 'ghp_abcdefghijklmnop1234567890'\nAPI_KEY=Zq8x4kLm2PvN7wRt9s\n",
        )
        .unwrap();
        let netrc = read_file(directory.path(), r#"{"path": ".netrc"}"#);
        assert_eq!(
            netrc["content"],
            "1|machine example.test login alice password «redacted-secret»"
        );
        let source = read_file(directory.path(), r#"{"path": "app.py"}"#);
        assert_eq!(
            source["content"],
            "1|MAX_TOKENS=100\n2|KEY = '«redacted:ghp_…»'\n3|API_KEY=Zq8x4kLm2PvN7wRt9s"
        );
    }

    #[test]
    fn reads_follow_the_reference_budget_hints_and_suggestions() {
        let directory = tempfile::tempdir().unwrap();
        let body: String = (1..=3000).map(|i| format!("row {i}\n")).collect();
        std::fs::write(directory.path().join("big.txt"), &body).unwrap();
        std::fs::write(directory.path().join("empty.txt"), "").unwrap();
        std::fs::write(directory.path().join("config.yaml"), "a: 1\n").unwrap();
        let page = read_file(directory.path(), r#"{"path": "big.txt"}"#);
        assert_eq!(page["total_lines"], 3000);
        assert_eq!(page["truncated"], true);
        assert_eq!(
            page["hint"],
            "Use offset=2001 to continue reading (showing 1-2000 of 3000 lines)"
        );
        let long: String = (1..=2500)
            .map(|i| format!("{i} {}\n", "x".repeat(100)))
            .collect();
        std::fs::write(directory.path().join("long.txt"), &long).unwrap();
        let budget = read_file(directory.path(), r#"{"path": "long.txt", "limit": 2000}"#);
        assert_eq!(budget["truncated_by"], "bytes");
        assert!(budget["hint"]
            .as_str()
            .unwrap()
            .starts_with("Output truncated at the 100,000-char read budget"));
        assert!(budget["content"].as_str().unwrap().chars().count() <= 100_000);
        assert_eq!(
            read_file(directory.path(), r#"{"path": "empty.txt"}"#)["hint"],
            "File is empty (0 bytes)."
        );
        let past = read_file(directory.path(), r#"{"path": "config.yaml", "offset": 9}"#);
        assert!(past["hint"]
            .as_str()
            .unwrap()
            .contains("beyond the end of the file (1 lines total)"));
        let missing = read_file(directory.path(), r#"{"path": "config.yml"}"#);
        assert_eq!(missing["error"], "File not found: config.yml");
        assert_eq!(missing["not_found"], true);
        // The suggestion is `directory.join(name)`, so it uses the platform separator.
        assert_eq!(
            missing["similar_files"][0],
            format!(".{}config.yaml", std::path::MAIN_SEPARATOR)
        );
    }

    #[test]
    fn reads_paginated_utf8_with_one_based_line_numbers() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("file.txt"), "one\nдва\nthree\n").unwrap();
        let result = read_file(
            directory.path(),
            r#"{"path":"file.txt","offset":2,"limit":1}"#,
        );
        assert_eq!(result["content"], "2|два");
        assert_eq!(result["total_lines"], 3);
        assert_eq!(result["file_size"], 17);
        assert_eq!(result["truncated"], true);
    }

    #[test]
    fn rejects_paths_outside_the_working_directory() {
        let directory = tempfile::tempdir().unwrap();
        let outside = tempfile::NamedTempFile::new().unwrap();
        let arguments = json!({"path": outside.path()}).to_string();
        let result = read_file(directory.path(), &arguments);
        assert_eq!(result["error"], "Path is outside the working directory");
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_pointing_outside_the_working_directory() {
        let directory = tempfile::tempdir().unwrap();
        let outside = tempfile::NamedTempFile::new().unwrap();
        std::os::unix::fs::symlink(outside.path(), directory.path().join("link")).unwrap();
        let result = read_file(directory.path(), r#"{"path":"link"}"#);
        assert_eq!(result["error"], "Path is outside the working directory");
    }

    #[test]
    fn rejects_invalid_pagination_and_returns_error_for_missing_files() {
        let directory = tempfile::tempdir().unwrap();
        let invalid = read_file(directory.path(), r#"{"path":"file","offset":0}"#);
        assert_eq!(invalid["error"], "Invalid offset");
        let missing = read_file(directory.path(), r#"{"path":"missing"}"#);
        assert!(missing["error"].is_string());
    }

    #[test]
    fn rejects_project_env_files_even_through_a_symlink() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join(".env"), "TOKEN=secret").unwrap();
        let direct = read_file(directory.path(), r#"{"path":".env"}"#);
        assert!(direct["error"].is_string());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(".env", directory.path().join("env-link")).unwrap();
            let linked = read_file(directory.path(), r#"{"path":"env-link"}"#);
            assert!(linked["error"].is_string());
        }
    }

    #[test]
    fn summarize_tool_result_extracts_python_traceback_exception_line() {
        let payload = json!({
            "exit_code": 1,
            "output": "Traceback (most recent call last):\n  File \"<string>\", line 4, in <module>\nKeyError: 'Лист1'\n"
        });
        let summary = super::summarize_tool_result("execute_code", &payload, false, false).unwrap();
        assert_eq!(summary, "exit 1 · KeyError: 'Лист1'");
    }

    #[test]
    fn apply_mcp_instructions_appends_connected_server_guidance() {
        assert_eq!(
            super::apply_mcp_instructions("Base prompt", &[]),
            "Base prompt"
        );
        let combined = super::apply_mcp_instructions(
            "Base prompt",
            &[("a3_ds".into(), "Call ds_overview first.".into())],
        );
        assert!(combined.starts_with("Base prompt\n\n## MCP Server Instructions"));
        assert!(combined.contains("### a3_ds\nCall ds_overview first."));
    }

    #[test]
    fn old_tool_images_give_way_to_new_ones() {
        use crate::turn::*;
        let png = |width: u32, height: u32| {
            let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
            bytes.extend(width.to_be_bytes());
            bytes.extend(height.to_be_bytes());
            bytes.extend([8, 2, 0, 0, 0, 0, 0, 0, 0]);
            let data = crate::providers::oauth::base64_encode(&bytes);
            json!({"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{data}")}})
        };
        let shown = |parts: Vec<Value>| {
            let caption = json!({"type": "text", "text": format!("{TOOL_IMAGES_CAPTION}:")});
            let content = [vec![caption], parts].concat();
            json!({"role": "user", "content": content})
        };
        let mut messages = vec![
            json!({"role": "user", "content": [{"type": "text", "text": "Q"}, png(50, 10)]}),
            shown(vec![png(100, 10), png(100, 20)]),
            shown(vec![png(100, 30)]),
        ];
        assert_eq!(tool_image_bytes(&messages), 26_000);
        assert!(!drop_old_tool_images(&mut messages, 24_000));
        assert!(drop_old_tool_images(&mut messages, 20_000));
        assert_eq!(messages[1]["content"][1]["text"], OLD_IMAGE_NOTE);
        assert_eq!(messages[1]["content"][2]["type"], "image_url");
        // The newest picture and those of the person stay.
        assert!(drop_old_tool_images(&mut messages, 0));
        assert!(!drop_old_tool_images(&mut messages, 0));
        assert_eq!(tool_image_bytes(&messages), 14_000);
    }

    #[test]
    fn the_oldest_images_go_first_when_there_are_too_many() {
        use crate::turn::*;
        let message = |text: &str, images: usize| {
            let mut parts = vec![json!({"type": "text", "text": text})];
            parts.resize(
                images + 1,
                json!({"type": "image_url", "image_url": {"url": "x"}}),
            );
            json!({"role": "user", "content": parts})
        };
        let left = |images: &[(&str, usize)], limit: usize| {
            let mut messages = vec![json!({"role": "system", "content": "S"})];
            messages.extend(images.iter().map(|&(text, count)| message(text, count)));
            let dropped = drop_old_images(&mut messages, limit);
            let counts: Vec<usize> = messages[1..].iter().map(count_images).collect();
            (dropped, counts)
        };
        let shown = TOOL_IMAGES_CAPTION;
        assert_eq!(left(&[("old", 2), (shown, 2)], 4), (false, vec![2, 2]));
        // Down to a half of the limit, and the question keeps its picture.
        let many = [
            ("old", 3),
            ("question", 1),
            (shown, 1),
            (shown, 1),
            (shown, 1),
        ];
        assert_eq!(left(&many, 6), (true, vec![0, 1, 0, 1, 1]));
        // Everything the person has just sent, as far as it fits.
        assert_eq!(left(&[("old", 3), ("question", 5)], 6), (true, vec![0, 5]));
        assert_eq!(left(&[("question", 9)], 6), (true, vec![6]));
        // What the model has just opened comes before that.
        assert_eq!(left(&[("question", 6), (shown, 2)], 6), (true, vec![4, 2]));
        assert_eq!(left(&[("question", 1), (shown, 1)], 1), (true, vec![0, 1]));
    }

    #[test]
    fn build_mcp_multimodal_image_encodes_verified_png_as_data_url() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("preview.png");
        let png = [
            0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D,
        ];
        std::fs::write(&path, png).unwrap();
        let img =
            super::build_mcp_multimodal_image("mcp__a3_ds__ds_preview", &path).expect("valid png");
        assert_eq!(img["media_type"], "image/png");
        assert!(img["data_url"]
            .as_str()
            .unwrap()
            .starts_with("data:image/png;base64,"));
        assert_eq!(
            img["label"],
            "Image from mcp__a3_ds__ds_preview (preview.png)"
        );

        let not_img = dir.path().join("notes.txt");
        std::fs::write(&not_img, b"plain text").unwrap();
        assert!(super::build_mcp_multimodal_image("mcp__a3_ds__ds_preview", &not_img).is_none());
    }
}
