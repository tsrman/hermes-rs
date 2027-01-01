//! `delegate_task`: subagents that each work on one goal and return a summary.
//!
//! A child is a fresh turn with its own conversation, file tracking, working directory and task
//! list. It never sees the parent's conversation: only the goal and the context it is given. It
//! cannot delegate, ask questions, write memory, send messages or schedule work. A child has no
//! person to ask, so a request that the approval rules do not settle is refused, unless
//! `delegation.subagent_auto_approve` is set. Children of one call run in parallel and the call
//! returns when all have finished. With `background=true` it returns at once, the children outlive
//! the turn, and their results come as one report (see `background`).

use crate::paths::PathExt;
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use futures_util::future::join_all;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::approval_policy::{self, Verdict};
use crate::mcp::McpClients;
use crate::providers::ProviderError;
use crate::tools::{BoxFuture, ToolContext};
use crate::turn::{
    ApprovalAction, ApprovalDecision, ApprovalRequest, ModelRoute, TurnError, TurnEvent,
    TurnHistory, TurnOptions, TurnOutcome,
};

pub(crate) const DELEGATE_TASK: &str = "delegate_task";

/// Tools a leaf child never has.
pub(crate) const BLOCKED_FOR_CHILDREN: [&str; 5] = [
    "delegate_task",
    "clarify",
    "memory",
    "send_message",
    "cronjob_manage",
];

/// Tools blocked for every child regardless of `max_spawn_depth`.
const ALWAYS_BLOCKED_FOR_CHILDREN: [&str; 4] =
    ["clarify", "memory", "send_message", "cronjob_manage"];

const MIN_BATCH_GOAL_LEN: usize = 10;
const COMPLETION_INSTRUCTIONS: &str = "\nComplete this task using the tools available to you. When finished, provide a clear, concise summary of:\n- What you did\n- What you found or accomplished\n- Any files you created or modified\n- Any issues encountered\n\nImportant workspace rule: Never assume a repository lives at /workspace/... or any other container-style path unless the task/context explicitly gives that path. If no exact local path is provided, discover it first before issuing git/workdir-specific commands.\n\nKeep your final summary tight: lead with outcomes, prefer bullet points over paragraphs, and don't replay your whole process. Your response is returned to the parent agent as a summary, and overlong summaries crowd out the parent's context window.";

fn default_max_spawn_depth() -> u32 {
    1
}

/// `delegation.*` from the profile's configuration.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct DelegationSettings {
    pub max_concurrent_children: usize,
    /// Children one finite one-shot run may spawn in all; 0 is unlimited.
    pub oneshot_max_children: u32,
    /// Turns a child may take (`delegation.max_iterations`).
    pub max_iterations: u32,
    /// Approve what the rules leave open instead of refusing it.
    pub subagent_auto_approve: bool,
    /// Per-child timeout in seconds (`delegation.child_timeout_seconds`, floor 30s; `None` = no cap).
    #[serde(default)]
    pub child_timeout_seconds: Option<f64>,
    /// Maximum delegation nesting depth (`delegation.max_spawn_depth`, default 1, floor 1).
    #[serde(default = "default_max_spawn_depth")]
    pub max_spawn_depth: u32,
}

impl Default for DelegationSettings {
    fn default() -> Self {
        Self {
            max_concurrent_children: 10,
            oneshot_max_children: 2,
            max_iterations: 250,
            subagent_auto_approve: false,
            child_timeout_seconds: None,
            max_spawn_depth: 1,
        }
    }
}

/// Parse `delegation.child_timeout_seconds` matching `delegate_tool_config.py::_parse_timeout`:
/// `<= 0` disables (`None`), positive values are floored at 30.0s.
pub fn parse_child_timeout_seconds(raw: &serde_yaml::Value) -> Option<f64> {
    let parsed = match raw {
        serde_yaml::Value::Number(n) => n.as_f64(),
        serde_yaml::Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }?;
    if !parsed.is_finite() || parsed <= 0.0 {
        None
    } else {
        Some(parsed.max(30.0))
    }
}

impl DelegationSettings {
    pub(crate) fn from_config(
        config: &serde_yaml::Value,
        secrets: &std::collections::HashMap<String, String>,
    ) -> Self {
        let section = &config["delegation"];
        let number = |key: &str| {
            let value = &section[key];
            value
                .as_i64()
                .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
        };
        let defaults = Self::default();
        let child_timeout_seconds = match section.get("child_timeout_seconds") {
            Some(v) if !v.is_null() => parse_child_timeout_seconds(v),
            _ => std::env::var("DELEGATION_CHILD_TIMEOUT_SECONDS")
                .ok()
                .or_else(|| secrets.get("DELEGATION_CHILD_TIMEOUT_SECONDS").cloned())
                .and_then(|raw| parse_child_timeout_seconds(&serde_yaml::Value::String(raw))),
        };
        let max_spawn_depth = number("max_spawn_depth")
            .or_else(|| {
                std::env::var("DELEGATION_MAX_SPAWN_DEPTH")
                    .ok()
                    .or_else(|| secrets.get("DELEGATION_MAX_SPAWN_DEPTH").cloned())
                    .and_then(|raw| raw.trim().parse::<i64>().ok())
            })
            .map_or(defaults.max_spawn_depth, |n| n.max(1) as u32);
        Self {
            max_concurrent_children: number("max_concurrent_children")
                .map_or(defaults.max_concurrent_children, |n| n.max(1) as usize),
            oneshot_max_children: number("oneshot_max_children")
                .map_or(defaults.oneshot_max_children, |n| n.max(0) as u32),
            max_iterations: number("max_iterations")
                .map_or(defaults.max_iterations, |n| n.max(1) as u32),
            subagent_auto_approve: matches!(
                &section["subagent_auto_approve"],
                serde_yaml::Value::Bool(true)
            ) || section["subagent_auto_approve"].as_str().is_some_and(
                |text| {
                    matches!(
                        text.trim().to_lowercase().as_str(),
                        "true" | "yes" | "1" | "on"
                    )
                },
            ),
            child_timeout_seconds,
            max_spawn_depth,
        }
    }
}

struct LiveSubagent {
    subagent_id: String,
    goal: String,
    started_at: Instant,
    stop_flag: Arc<AtomicBool>,
    steer_queue: Arc<Mutex<Vec<String>>>,
    background: bool,
}

struct FinishedSubagent {
    task: Task,
    history: Option<TurnHistory>,
    claimed: bool,
}

#[derive(Default)]
struct SubagentRegistry {
    next_seq: u64,
    live: BTreeMap<String, LiveSubagent>,
    finished: BTreeMap<String, FinishedSubagent>,
    /// The tasks that carry background children.
    tasks: Vec<tokio::task::AbortHandle>,
}

type Registry = Arc<Mutex<SubagentRegistry>>;

/// The registries of conversations, which outlive their turns.
static CONVERSATIONS: LazyLock<Mutex<HashMap<String, Registry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Finished children that a conversation can still continue.
const MAX_FINISHED: usize = 32;

fn conversation(scope: &str) -> Option<Registry> {
    let conversations = CONVERSATIONS.lock().unwrap_or_else(|p| p.into_inner());
    conversations.get(scope).cloned()
}

/// The goals of the children that run in the background of a conversation.
pub(crate) fn background_goals(scope: &str) -> Vec<String> {
    let Some(registry) = conversation(scope) else {
        return Vec::new();
    };
    let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    let children = registry.live.values().filter(|child| child.background);
    children.map(|child| child.goal.clone()).collect()
}

/// Stop the background children of a conversation at once and without a report.
pub(crate) fn abort_background(scope: &str) {
    let Some(registry) = conversation(scope) else {
        return;
    };
    let tasks = {
        let mut registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        registry.live.retain(|_, child| !child.background);
        std::mem::take(&mut registry.tasks)
    };
    for task in tasks {
        task.abort();
    }
}

pub(crate) fn forget_conversation(scope: &str) {
    abort_background(scope);
    let mut conversations = CONVERSATIONS.lock().unwrap_or_else(|p| p.into_inner());
    conversations.remove(scope);
}

/// What children need to outlive the turn that starts them.
#[derive(Clone)]
struct BackgroundHost {
    mcp: Option<Arc<McpClients>>,
    approval_policy: Option<Arc<approval_policy::ApprovalPolicy>>,
}

/// The settings with what one run has spent, plus its in-process subagent control registry.
#[derive(Clone)]
pub struct Delegation {
    pub settings: DelegationSettings,
    /// Whether this is a finite one-shot run, whose child budget is limited.
    pub oneshot: bool,
    /// `delegation.model` and friends: the route subagents use instead of the parent's. A pinned
    /// route never borrows the parent's fallback chain.
    route: Option<ModelRoute>,
    spawned: Arc<AtomicU32>,
    registry: Registry,
    /// Set where a conversation can take results after the turn.
    background: Option<BackgroundHost>,
}

impl Delegation {
    pub fn new(settings: DelegationSettings, oneshot: bool) -> Self {
        Self {
            settings,
            oneshot,
            route: None,
            spawned: Arc::default(),
            registry: Arc::default(),
            background: None,
        }
    }

    pub fn with_route(mut self, route: Option<ModelRoute>) -> Self {
        self.route = route;
        self
    }

    /// Children belong to the conversation `scope`, not to one turn: they may work in the
    /// background, and later turns can steer, stop and continue them.
    pub fn in_conversation(
        mut self,
        scope: &str,
        mcp: Option<Arc<McpClients>>,
        approval_policy: Option<Arc<approval_policy::ApprovalPolicy>>,
    ) -> Self {
        let mut conversations = CONVERSATIONS.lock().unwrap_or_else(|p| p.into_inner());
        self.registry = Arc::clone(conversations.entry(scope.to_owned()).or_default());
        self.background = Some(BackgroundHost {
            mcp,
            approval_policy,
        });
        self
    }

    pub(crate) fn offers_background(&self) -> bool {
        self.background.is_some()
    }

    fn allocate_id(&self) -> String {
        let mut reg = self.registry.lock().unwrap_or_else(|p| p.into_inner());
        reg.next_seq += 1;
        format!("sa_{:08x}", reg.next_seq)
    }

    fn register_live(
        &self,
        subagent_id: String,
        goal: String,
        background: bool,
    ) -> (Arc<AtomicBool>, Arc<Mutex<Vec<String>>>) {
        let mut reg = self.registry.lock().unwrap_or_else(|p| p.into_inner());
        // A background child is registered when it is dispatched and again when it starts.
        if let Some(live) = reg.live.get(&subagent_id) {
            return (Arc::clone(&live.stop_flag), Arc::clone(&live.steer_queue));
        }
        let stop_flag = Arc::new(AtomicBool::new(false));
        let steer_queue = Arc::new(Mutex::new(Vec::new()));
        reg.live.insert(
            subagent_id.clone(),
            LiveSubagent {
                subagent_id,
                goal,
                started_at: Instant::now(),
                stop_flag: Arc::clone(&stop_flag),
                steer_queue: Arc::clone(&steer_queue),
                background,
            },
        );
        (stop_flag, steer_queue)
    }

    fn finish_live(
        &self,
        subagent_id: &str,
        task: Task,
        history: Option<TurnHistory>,
    ) -> Vec<String> {
        let mut reg = self.registry.lock().unwrap_or_else(|p| p.into_inner());
        let missed = reg
            .live
            .remove(subagent_id)
            .map(|live| {
                let mut q = live.steer_queue.lock().unwrap_or_else(|p| p.into_inner());
                std::mem::take(&mut *q)
            })
            .unwrap_or_default();
        if let Some(hist) = history {
            reg.finished.insert(
                subagent_id.to_owned(),
                FinishedSubagent {
                    task,
                    history: Some(hist),
                    claimed: false,
                },
            );
            while reg.finished.len() > MAX_FINISHED {
                reg.finished.pop_first();
            }
        } else {
            reg.finished.remove(subagent_id);
        }
        missed
    }

    /// Snapshot of currently running subagents (for `action="list"` and external callers).
    pub fn list_live(&self) -> Vec<Value> {
        let reg = self.registry.lock().unwrap_or_else(|p| p.into_inner());
        reg.live
            .values()
            .map(|entry| {
                json!({
                    "subagent_id": entry.subagent_id,
                    "goal": entry.goal,
                    "status": if entry.stop_flag.load(Ordering::SeqCst) { "stopping" } else { "running" },
                    "elapsed_seconds": round2(entry.started_at.elapsed()),
                })
            })
            .collect()
    }

    /// Queue steering guidance for a currently running subagent (`action="steer"`).
    pub fn steer_live(&self, subagent_id: &str, message: &str) -> bool {
        let reg = self.registry.lock().unwrap_or_else(|p| p.into_inner());
        let Some(entry) = reg.live.get(subagent_id) else {
            return false;
        };
        if entry.stop_flag.load(Ordering::SeqCst) {
            return false;
        }
        entry
            .steer_queue
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(message.to_owned());
        true
    }

    /// Request cooperative cancellation of a running subagent (`action="stop"`).
    pub fn stop_live(&self, subagent_id: &str) -> bool {
        let reg = self.registry.lock().unwrap_or_else(|p| p.into_inner());
        let Some(entry) = reg.live.get(subagent_id) else {
            return false;
        };
        entry.stop_flag.store(true, Ordering::SeqCst);
        true
    }

    /// Background children of several calls add up, so the limit of one call holds for all.
    fn room_for(&self, requested: usize, background: bool) -> Result<(), String> {
        if !background {
            return Ok(());
        }
        let reg = self.registry.lock().unwrap_or_else(|p| p.into_inner());
        let running = reg.live.values().filter(|child| child.background).count();
        let limit = self.settings.max_concurrent_children;
        if running + requested > limit {
            return Err(format!(
                "{running} subagents already run in the background; with {requested} more there would be over {limit} (delegation.max_concurrent_children). Wait for their results, or leave background out."
            ));
        }
        Ok(())
    }

    fn claim_finished(&self, subagent_id: &str) -> Result<(Task, TurnHistory), String> {
        let mut reg = self.registry.lock().unwrap_or_else(|p| p.into_inner());
        if reg.live.contains_key(subagent_id) {
            return Err(format!(
                "Subagent '{subagent_id}' is still running: use action='steer' to send it this message."
            ));
        }
        let Some(record) = reg.finished.get_mut(subagent_id) else {
            return Err(format!(
                "No finished subagent '{subagent_id}' in this conversation's spawn tree can be continued (unknown id, not yours, or no longer retained). Spawn a new task instead."
            ));
        };
        if record.claimed {
            return Err(format!(
                "Subagent '{subagent_id}' is already being continued. Wait for that run to finish before continuing it again."
            ));
        }
        let Some(history) = record.history.take() else {
            return Err(format!(
                "Subagent '{subagent_id}' has no saved transcript to continue from. Spawn a new task instead."
            ));
        };
        record.claimed = true;
        Ok((record.task.clone(), history))
    }

    fn release_finished(&self, subagent_id: &str, history: TurnHistory) {
        let mut reg = self.registry.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(record) = reg.finished.get_mut(subagent_id) {
            record.history = Some(history);
            record.claimed = false;
        }
    }

    /// Charge `requested` children against the one-shot budget; the error says to do the work inline.
    fn charge(&self, requested: u32) -> Result<(), String> {
        let cap = self.settings.oneshot_max_children;
        if !self.oneshot || cap == 0 {
            return Ok(());
        }
        let mut spent = self.spawned.load(Ordering::SeqCst);
        loop {
            if spent + requested > cap {
                return Err(format!(
                    "Delegation budget for this one-shot run is exhausted ({spent}/{cap} subagents used; delegation.oneshot_max_children). Do the remaining work yourself in this session — reviewing your own diff and running the tests inline is expected here, not a delegated review."
                ));
            }
            match self.spawned.compare_exchange(
                spent,
                spent + requested,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return Ok(()),
                Err(now) => spent = now,
            }
        }
    }
}

pub(crate) fn schema(max_children: usize, background: bool) -> Value {
    let mut schema: Value =
        serde_json::from_str(include_str!("schemas/delegate_task.json")).unwrap_or_default();
    if let Some(text) = schema
        .pointer_mut("/parameters/properties/tasks/description")
        .filter(|text| text.is_string())
    {
        let replaced = text.as_str().unwrap_or_default().replace(
            "up to 10 for this user",
            &format!("up to {max_children} for this user"),
        );
        *text = Value::String(replaced);
    }
    // The reference sends children to the background by itself. Here the model asks for it, and
    // only where the conversation can take the results later.
    let (results, lasting) = if background {
        schema["parameters"]["properties"]["background"] = json!({"type": "boolean", "default": false,
            "description": "For 'spawn' and 'continue': return at once and report the results when all children of this call have finished."});
        (
            format!("{WITHIN_THE_CALL} {IN_THE_BACKGROUND}"),
            "cronjob. Stopping the turn stops the subagents inside the call. Background subagents go on until they finish, the user stops them (/background stop, /new) or the program exits.",
        )
    } else {
        (
            format!("{WITHIN_THE_CALL} {NOTHING_AFTER_THE_CALL}"),
            "cronjob. Stopping the turn stops the subagents.",
        )
    };
    if let Some(text) = schema["description"].as_str() {
        let mut text = text.to_owned();
        for (from, to, instead) in [
            (
                "Sessions without a later-result consumer",
                "\n\nUSE FOR",
                results.as_str(),
            ),
            ("cronjob or terminal(", "\n\nRULES", lasting),
        ] {
            let start = text.find(from);
            let end = start.and_then(|at| Some(at + text[at..].find(to)?));
            if let (Some(start), Some(end)) = (start, end) {
                text.replace_range(start..end, instead);
            }
        }
        schema["description"] = Value::String(text);
    }
    json!({"type": "function", "function": schema})
}

const WITHIN_THE_CALL: &str = "The children work in parallel inside this call, which returns when all have finished, with their results.";
const NOTHING_AFTER_THE_CALL: &str =
    "Nothing goes on after it has returned: never say that subagents work in the background.";
const IN_THE_BACKGROUND: &str = "With background=true the call returns at once with the ids of the children, and they go on when your turn has ended; their results come to you later in one message, tagged [BACKGROUND SUBAGENT NOTIFICATION]. Use it only when the user wants to go on talking meanwhile, or when you have independent work to do. Then say what is running and END YOUR TURN: never wait or poll. Background children share the files with you, so leave alone the files they work on. Never say that subagents work in the background unless you started them with background=true.";

#[derive(Clone, Debug)]
struct Task {
    goal: String,
    context: Option<String>,
    output_schema: Option<Value>,
}

fn normalize(args: &Value, max_children: usize) -> Result<Vec<Task>, String> {
    let mut tasks = args.get("tasks").cloned().unwrap_or(Value::Null);
    if tasks.is_null() {
        if let Some(goal) = args.get("goal").and_then(Value::as_str) {
            let mut single = Map::new();
            single.insert("goal".into(), Value::String(goal.to_owned()));
            if let Some(ctx) = args.get("context") {
                single.insert("context".into(), ctx.clone());
            }
            if let Some(schema) = args.get("output_schema") {
                single.insert("output_schema".into(), schema.clone());
            }
            tasks = Value::Array(vec![Value::Object(single)]);
        }
    }
    if let Value::String(text) = &tasks {
        tasks = match serde_json::from_str::<Value>(text) {
            Ok(Value::Array(items)) => Value::Array(items),
            Ok(other) => {
                return Err(format!(
                    "tasks must be a JSON array of task objects; parsed {} instead.",
                    match other {
                        Value::Object(_) => "dict",
                        Value::String(_) => "str",
                        Value::Number(_) => "number",
                        Value::Bool(_) => "bool",
                        _ => "NoneType",
                    }
                ))
            }
            Err(error) => {
                return Err(format!(
                    "tasks must be a JSON array of task objects; received a string that could not be parsed as JSON ({}).",
                    error.to_string().split(" at line").next().unwrap_or("invalid")
                ))
            }
        };
    }
    let items = match tasks {
        Value::Array(items) if !items.is_empty() => items,
        Value::Null | Value::Array(_) => {
            return Err("No tasks provided. Pass tasks=[{goal: '...', context: '...'}, ...] — one entry per subagent (a single task is a one-entry array).".into())
        }
        _ => return Err("tasks must be an array of task objects.".into()),
    };
    if items.len() > max_children {
        return Err(format!(
            "Too many tasks: {} provided, but max_concurrent_children is {max_children}. Either reduce the task count, split into multiple delegate_task calls, or increase delegation.max_concurrent_children in config.yaml.",
            items.len()
        ));
    }
    let mut out = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let Some(object) = item.as_object() else {
            return Err(format!(
                "Task {index} must be an object, got {}.",
                match item {
                    Value::String(_) => "str",
                    Value::Array(_) => "list",
                    Value::Number(_) => "int",
                    Value::Bool(_) => "bool",
                    _ => "NoneType",
                }
            ));
        };
        let goal = object
            .get("goal")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if goal.trim().is_empty() {
            return Err(format!("Task {index} is missing a 'goal'."));
        }
        let squeezed = goal
            .to_lowercase()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let is_placeholder = squeezed == "todo"
            || squeezed.strip_prefix("task").is_some_and(|rest| {
                let rest = rest.trim_start();
                !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit())
            });
        if is_placeholder {
            return Err(format!(
                "Task {index} has a placeholder goal ({:?}). Replace it with a specific, self-contained description of what the subagent should accomplish.",
                goal.trim()
            ));
        }
        if goal.trim().chars().count() < MIN_BATCH_GOAL_LEN && items.len() > 1 {
            return Err(format!(
                "Task {index} goal is too short ({:?}). Write a specific, self-contained goal of at least {MIN_BATCH_GOAL_LEN} characters so the subagent knows exactly what to do.",
                goal.trim()
            ));
        }
        let schema = match object.get("output_schema") {
            None | Some(Value::Null) => None,
            Some(Value::Object(map)) if !map.is_empty() => Some(Value::Object(map.clone())),
            Some(Value::Object(_)) => None,
            Some(_) => {
                return Err(format!(
                    "Task {index}: output_schema must be a JSON Schema object."
                ))
            }
        };
        out.push(Task {
            goal: goal.trim().to_owned(),
            context: object
                .get("context")
                .and_then(Value::as_str)
                .filter(|text| !text.trim().is_empty())
                .map(str::to_owned),
            output_schema: schema,
        });
    }
    Ok(out)
}

fn child_system_prompt(workspace: &str, embedded_python: bool) -> String {
    let mut prompt = format!(
        "You are a focused subagent working on a specific delegated task.\n\nWORKSPACE PATH:\n{workspace}\nUse this exact path for local repository/workdir operations unless the task explicitly says otherwise.\n{COMPLETION_INSTRUCTIONS}"
    );
    if embedded_python {
        prompt.push_str("\n\n");
        prompt.push_str(crate::system_prompt::RUSTPYTHON_RUNTIME_HINT);
    }
    prompt
}

fn child_task_message(task: &Task) -> String {
    let mut context = task.context.clone().unwrap_or_default();
    if let Some(schema) = &task.output_schema {
        if !context.is_empty() {
            context.push_str("\n\n");
        }
        context.push_str(&format!(
            "OUTPUT CONTRACT: your final answer must be a single JSON value that validates against this JSON Schema (no prose around it, no code fence):\n{schema}"
        ));
    }
    if context.trim().is_empty() {
        task.goal.clone()
    } else {
        format!("CONTEXT:\n{context}\n\nTASK:\n{}", task.goal)
    }
}

/// The first violation of the parts of JSON Schema a child's answer is likely to be held to:
/// `type`, `required`, `properties`, `items` and `enum`.
fn schema_errors(value: &Value, schema: &Value, path: &str, out: &mut Vec<String>) {
    let here = if path.is_empty() {
        "$".to_owned()
    } else {
        path.to_owned()
    };
    if let Some(expected) = schema.get("type") {
        let names: Vec<&str> = match expected {
            Value::String(name) => vec![name.as_str()],
            Value::Array(items) => items.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        };
        let fits = |name: &str| match name {
            "object" => value.is_object(),
            "array" => value.is_array(),
            "string" => value.is_string(),
            "boolean" => value.is_boolean(),
            "null" => value.is_null(),
            "integer" => value.is_i64() || value.is_u64(),
            "number" => value.is_number(),
            _ => true,
        };
        if !names.is_empty() && !names.iter().any(|name| fits(name)) {
            out.push(format!(
                "{here}: {value} is not of type {}",
                names.join(", ")
            ));
            return;
        }
    }
    if let Some(options) = schema.get("enum").and_then(Value::as_array) {
        if !options.contains(value) {
            out.push(format!(
                "{here}: {value} is not one of {}",
                Value::Array(options.clone())
            ));
        }
    }
    if let (Some(object), Some(required)) = (
        value.as_object(),
        schema.get("required").and_then(Value::as_array),
    ) {
        for name in required.iter().filter_map(Value::as_str) {
            if !object.contains_key(name) {
                out.push(format!("{here}: '{name}' is a required property"));
            }
        }
    }
    if let (Some(object), Some(properties)) = (
        value.as_object(),
        schema.get("properties").and_then(Value::as_object),
    ) {
        for (name, sub) in properties {
            if let Some(inner) = object.get(name) {
                schema_errors(inner, sub, &format!("{here}.{name}"), out);
            }
        }
    }
    if let (Some(items), Some(sub)) = (value.as_array(), schema.get("items")) {
        for (index, inner) in items.iter().enumerate() {
            schema_errors(inner, sub, &format!("{here}[{index}]"), out);
        }
    }
}

/// The JSON in an answer that may carry a code fence or a sentence around it.
fn json_candidate(text: &str) -> String {
    let trimmed = text.trim();
    if let (Some(start), Some(end)) = (trimmed.find("```"), trimmed.rfind("```")) {
        if end > start {
            let inner = &trimmed[start + 3..end];
            let inner = inner.strip_prefix("json").unwrap_or(inner);
            return inner.trim().to_owned();
        }
    }
    let first = trimmed.find(['{', '[']);
    let last = trimmed.rfind(['}', ']']);
    match (first, last) {
        (Some(a), Some(b)) if b > a => trimmed[a..=b].to_owned(),
        _ => trimmed.to_owned(),
    }
}

fn validate(text: &str, schema: &Value) -> Vec<String> {
    match serde_json::from_str::<Value>(&json_candidate(text)) {
        Err(error) => vec![format!("answer is not valid JSON: {error}")],
        Ok(value) => {
            let mut errors = Vec::new();
            schema_errors(&value, schema, "", &mut errors);
            errors.truncate(10);
            errors
        }
    }
}

struct ChildRun {
    subagent_id: String,
    status: &'static str,
    exit_reason: &'static str,
    summary: String,
    error: Option<String>,
    api_calls: usize,
    input_tokens: u64,
    output_tokens: u64,
    trace: Vec<Value>,
    missed_steer: Vec<String>,
    history: Option<TurnHistory>,
}

/// What a child does when something needs approval and nobody can be asked.
fn answer_for_child(
    request: &ApprovalRequest,
    policy: Option<&approval_policy::ApprovalPolicy>,
    auto_approve: bool,
) -> ApprovalDecision {
    if matches!(request.action, ApprovalAction::Clarify) {
        return ApprovalDecision::Unavailable;
    }
    let effective = match policy {
        Some(policy) => Some(policy),
        None => approval_policy::installed(),
    };
    match effective.map(|policy| policy.decide(request)) {
        Some(Verdict::Allow) => ApprovalDecision::Approved,
        Some(Verdict::Deny) => ApprovalDecision::Denied,
        _ if auto_approve => ApprovalDecision::Approved,
        _ => ApprovalDecision::Denied,
    }
}

/// What every child of one call shares.
struct Family<'a> {
    options: &'a TurnOptions<'a>,
    delegation: &'a Delegation,
    route: &'a ModelRoute,
    fallbacks: &'a [ModelRoute],
    workspace: String,
    session: String,
    background: bool,
}

/// Clears up after a child whose turn was dropped because its parent was stopped.
struct AbandonedChild<'a> {
    delegation: &'a Delegation,
    id: &'a str,
    session: String,
    armed: bool,
}

impl Drop for AbandonedChild<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        {
            let registry = &self.delegation.registry;
            let mut registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            registry.live.remove(self.id);
            registry.finished.remove(self.id);
        }
        crate::terminal::forget_session(&self.session);
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let session = std::mem::take(&mut self.session);
            runtime.spawn(async move { crate::execute_code::end_session(&session).await });
        }
    }
}

async fn run_child(
    index: usize,
    subagent_id: String,
    task: &Task,
    initial_history: Option<TurnHistory>,
    followup_query: Option<String>,
    family: &Family<'_>,
) -> ChildRun {
    let (stop_flag, steer_queue) =
        family
            .delegation
            .register_live(subagent_id.clone(), task.goal.clone(), family.background);
    let mut abandoned = AbandonedChild {
        delegation: family.delegation,
        id: &subagent_id,
        session: format!("{}#{subagent_id}", family.session),
        armed: true,
    };
    let inner = run_child_inner(
        ChildRunSpec {
            index,
            subagent_id: subagent_id.clone(),
            task,
            initial_history,
            followup_query,
            stop_flag: Arc::clone(&stop_flag),
            steer_queue: Arc::clone(&steer_queue),
        },
        family,
    );
    let mut run = match family.delegation.settings.child_timeout_seconds {
        Some(secs) if secs > 0.0 => {
            match tokio::time::timeout(Duration::from_secs_f64(secs), inner).await {
                Ok(run) => run,
                Err(_) => ChildRun {
                    subagent_id: subagent_id.clone(),
                    status: "timeout",
                    exit_reason: "timeout",
                    summary: String::new(),
                    error: Some(format!(
                        "Subagent timed out after {secs:.0}s without finishing. Raise delegation.child_timeout_seconds in config.yaml if these tasks legitimately take longer."
                    )),
                    api_calls: 0,
                    input_tokens: 0,
                    output_tokens: 0,
                    trace: Vec::new(),
                    missed_steer: Vec::new(),
                    history: None,
                },
            }
        }
        _ => inner.await,
    };
    crate::terminal::forget_session(&abandoned.session);
    crate::execute_code::end_session(&abandoned.session).await;
    abandoned.armed = false;
    let missed = family
        .delegation
        .finish_live(&subagent_id, task.clone(), run.history.take());
    run.missed_steer = missed;
    run
}

struct ChildRunSpec<'a> {
    index: usize,
    subagent_id: String,
    task: &'a Task,
    initial_history: Option<TurnHistory>,
    followup_query: Option<String>,
    stop_flag: Arc<AtomicBool>,
    steer_queue: Arc<Mutex<Vec<String>>>,
}

async fn run_child_inner(spec: ChildRunSpec<'_>, family: &Family<'_>) -> ChildRun {
    let ChildRunSpec {
        index,
        subagent_id,
        task,
        initial_history,
        followup_query,
        stop_flag,
        steer_queue,
    } = spec;
    let Family {
        options: parent,
        delegation,
        route,
        fallbacks,
        workspace,
        session: parent_session,
        background: _,
    } = family;
    let session = format!("{parent_session}#{subagent_id}");
    let next_depth = parent.delegate_depth.saturating_add(1);
    let policy = if next_depth >= delegation.settings.max_spawn_depth {
        parent.tools.without_tools(&BLOCKED_FOR_CHILDREN)
    } else {
        parent.tools.without_tools(&ALWAYS_BLOCKED_FOR_CHILDREN)
    };
    let child_offers_execute_code = (parent.can_run_terminal() || parent.can_execute_code())
        && parent.approval_timeout_secs.is_some()
        && policy.allows("execute_code");
    let child_embedded_python = child_offers_execute_code
        && crate::execute_code::uses_embedded_python(
            parent
                .terminal_env
                .map(crate::terminal::TerminalSettings::environment)
                .as_deref(),
            parent
                .terminal_env
                .and_then(|settings| settings.python_engine.as_deref()),
        );
    let prompt = child_system_prompt(workspace, child_embedded_python);
    let options = TurnOptions {
        single_query: false,
        session_id: Some(&session),
        max_turns: delegation.settings.max_iterations,
        tools: &policy,
        system_prompt_override: Some(&prompt),
        ephemeral_system_prompt: None,
        state_scope: None,
        prefill: None,
        child: Some(index),
        delegate_depth: next_depth,
        cancel_flag: Some(stop_flag.as_ref()),
        steer_queue: Some(steer_queue.as_ref()),
        user_queue: None,
        // Memory and clarify are off for children; the rest follows the parent.
        memory: None,
        compaction_guard: None,
        unfinished: None,
        ..**parent
    };
    let auto = delegation.settings.subagent_auto_approve;
    let mut query = followup_query.unwrap_or_else(|| child_task_message(task));
    let mut history = initial_history.unwrap_or_default();
    let mut api_calls = 0usize;
    let (mut input_tokens, mut output_tokens) = (0u64, 0u64);
    let mut trace: Vec<Value> = Vec::new();
    let mut attempts = 0;
    loop {
        let mut limit_text = String::new();
        let mut limit_hit = false;
        let mut finished: Vec<(String, bool)> = Vec::new();
        let outcome = crate::turn::run_turn(
            route,
            fallbacks,
            &query,
            options,
            history,
            |event| match event {
                TurnEvent::IterationLimit(_) => limit_hit = true,
                TurnEvent::Text(text) if limit_hit => limit_text.push_str(text),
                TurnEvent::ToolFinished {
                    name, succeeded, ..
                } => {
                    finished.push((name.to_owned(), succeeded));
                }
                _ => {}
            },
            move |request| {
                let decision = answer_for_child(&request, parent.approval_policy, auto);
                async move { decision }
            },
        )
        .await;
        trace.extend(
            finished
                .into_iter()
                .map(|(name, ok)| json!({"tool": name, "status": if ok { "ok" } else { "error" }})),
        );
        match outcome {
            Ok(TurnOutcome::Completed(done)) => {
                api_calls += done.assistant_messages();
                let (i, o) = done.usage();
                input_tokens += i;
                output_tokens += o;
                let summary = done.final_text();
                if let Some(schema) = &task.output_schema {
                    let errors = validate(&summary, schema);
                    if !errors.is_empty() && attempts == 0 {
                        // One bounded correction turn, carrying the errors verbatim.
                        attempts += 1;
                        query = format!(
                            "Your final answer did not pass validation. Validation errors:\n{}\n\nReply again with only the corrected JSON value that satisfies the schema:\n{schema}",
                            errors.iter().map(|e| format!("- {e}")).collect::<Vec<_>>().join("\n")
                        );
                        history = done.into_history();
                        continue;
                    }
                }
                let usable = !summary.trim().is_empty() && summary.trim() != "(empty)";
                return ChildRun {
                    subagent_id,
                    status: if usable { "completed" } else { "failed" },
                    exit_reason: "completed",
                    error: (!usable).then(|| "Subagent did not produce a response.".to_owned()),
                    summary,
                    api_calls,
                    input_tokens,
                    output_tokens,
                    trace,
                    missed_steer: Vec::new(),
                    history: Some(done.into_history()),
                };
            }
            Ok(TurnOutcome::Interrupted(done)) => {
                api_calls += done.assistant_messages();
                let (i, o) = done.usage();
                input_tokens += i;
                output_tokens += o;
                let summary = done.final_text();
                return ChildRun {
                    subagent_id,
                    status: "interrupted",
                    exit_reason: "interrupted",
                    summary,
                    error: Some("Subagent was stopped by parent request.".to_owned()),
                    api_calls,
                    input_tokens,
                    output_tokens,
                    trace,
                    missed_steer: Vec::new(),
                    history: Some(done.into_history()),
                };
            }
            Ok(TurnOutcome::IterationLimit(done)) => {
                api_calls += done.assistant_messages();
                let (i, o) = done.usage();
                input_tokens += i;
                output_tokens += o;
                let summary = if limit_text.is_empty() {
                    done.final_text()
                } else {
                    limit_text
                };
                return ChildRun {
                    subagent_id,
                    status: "completed",
                    exit_reason: "max_iterations",
                    summary,
                    error: None,
                    api_calls,
                    input_tokens,
                    output_tokens,
                    trace,
                    missed_steer: Vec::new(),
                    history: Some(done.into_history()),
                };
            }
            Err(error) => {
                let message = match error {
                    TurnError::Provider(ProviderError::Upstream { message, .. }) => {
                        format!("provider error: {message}")
                    }
                    TurnError::Provider(error) => format!("{error:?}"),
                    TurnError::InvalidCompletion(reason) => {
                        format!("The provider returned an invalid completion: {reason}.")
                    }
                    TurnError::InvalidIterationSummary => {
                        "The subagent could not summarize after reaching its budget.".to_owned()
                    }
                };
                return ChildRun {
                    subagent_id,
                    status: "failed",
                    exit_reason: "error",
                    summary: String::new(),
                    error: Some(message),
                    api_calls,
                    input_tokens,
                    output_tokens,
                    trace,
                    missed_steer: Vec::new(),
                    history: None,
                };
            }
        }
    }
}

fn format_result_entry(
    index: usize,
    task: &Task,
    run: &ChildRun,
    elapsed: Duration,
    model: &str,
) -> Value {
    let mut entry = Map::new();
    entry.insert("task_index".into(), json!(index));
    entry.insert("subagent_id".into(), json!(run.subagent_id));
    entry.insert("status".into(), json!(run.status));
    entry.insert("summary".into(), json!(run.summary));
    entry.insert("api_calls".into(), json!(run.api_calls));
    entry.insert("duration_seconds".into(), json!(round2(elapsed)));
    entry.insert("model".into(), json!(model));
    entry.insert("exit_reason".into(), json!(run.exit_reason));
    entry.insert(
        "truncated".into(),
        json!(run.exit_reason == "max_iterations"),
    );
    entry.insert(
        "tokens".into(),
        json!({"input": run.input_tokens, "output": run.output_tokens}),
    );
    entry.insert("tool_trace".into(), Value::Array(run.trace.clone()));
    if let Some(message) = &run.error {
        entry.insert("error".into(), json!(message));
    }
    if !run.missed_steer.is_empty() {
        entry.insert("missed_steer".into(), json!(run.missed_steer));
    }
    if let Some(schema) = &task.output_schema {
        let errors = if run.status == "completed" {
            validate(&run.summary, schema)
        } else {
            vec!["no answer".to_owned()]
        };
        entry.insert("schema_valid".into(), json!(errors.is_empty()));
        if !errors.is_empty() {
            entry.insert("schema_errors".into(), json!(errors));
            entry.insert("schema_note".into(), json!("Final answer does not satisfy the declared output_schema (after 1 retry); `summary` is the child's raw, UNVALIDATED final text — extract what you need from it yourself (see schema_errors) rather than re-running the task."));
        }
    }
    Value::Object(entry)
}

fn handle_control_action(
    action: &str,
    subagent_id: Option<&str>,
    message: Option<&str>,
    delegation: &Delegation,
) -> Value {
    let error = |text: String| json!({"error": text});
    if action == "list" {
        let entries = delegation.list_live();
        let mut payload = Map::new();
        payload.insert("action".into(), json!("list"));
        payload.insert("count".into(), json!(entries.len()));
        payload.insert("subagents".into(), Value::Array(entries.clone()));
        if entries.is_empty() {
            payload.insert(
                "note".into(),
                json!(
                    "No live subagents right now. Children that already finished have delivered (or will deliver) their results as normal completion messages — there is nothing to steer or stop."
                ),
            );
        }
        return Value::Object(payload);
    }

    let sid = subagent_id.map(str::trim).unwrap_or("");
    if sid.is_empty() {
        return error(format!(
            "action='{action}' requires subagent_id (from the spawn dispatch response or action='list')."
        ));
    }
    if action == "steer" {
        let text = message.map(str::trim).unwrap_or("");
        if text.is_empty() {
            return error(
                "action='steer' requires a non-empty 'message' describing the course correction."
                    .into(),
            );
        }
        if delegation.steer_live(sid, text) {
            return json!({
                "action": "steer",
                "subagent_id": sid,
                "status": "queued",
                "note": "Steering text queued. The subagent sees it appended to its next tool result — the current tool call is never cut. If the child finishes before a delivery boundary remains, the text is reported back as missed_steer in its completion entry."
            });
        }
        return error(format!(
            "No live subagent '{sid}' in this conversation's spawn tree. It may have already finished (its result arrives as a normal completion message). Use action='list' to see live children."
        ));
    }
    if action == "stop" {
        if delegation.stop_live(sid) {
            return json!({
                "action": "stop",
                "subagent_id": sid,
                "status": "interrupt_requested",
                "note": "The subagent stops at its next iteration boundary (in-flight tool calls are asked to cancel). Its partial result still re-enters the conversation as a completion message — do not wait or poll."
            });
        }
        return error(format!(
            "No live subagent '{sid}' in this conversation's spawn tree. It may have already finished (its result arrives as a normal completion message). Use action='list' to see live children."
        ));
    }
    error(format!(
        "Unknown action '{action}'. Use spawn (default), list, steer, stop, or continue."
    ))
}

/// One child to run: a new one, or a finished one with its conversation and next instruction.
struct Job {
    id: String,
    task: Task,
    continued: Option<(TurnHistory, String)>,
}

/// Run the children of one call and wait for all of them.
async fn run_jobs(jobs: Vec<Job>, family: &Family<'_>) -> Value {
    let started = Instant::now();
    let results = join_all(jobs.into_iter().enumerate().map(|(index, job)| async move {
        let began = Instant::now();
        let (history, query) = job.continued.unzip();
        let run = run_child(index, job.id, &job.task, history, query, family).await;
        format_result_entry(index, &job.task, &run, began.elapsed(), &family.route.model)
    }))
    .await;
    json!({"results": results, "total_duration_seconds": round2(started.elapsed())})
}

/// Owned copies of what the turn lends to its children.
struct Detached {
    delegation: Delegation,
    host: BackgroundHost,
    route: ModelRoute,
    fallbacks: Vec<ModelRoute>,
    scope: String,
    web: Option<crate::web_tools::WebSettings>,
    browser: Option<crate::browser_cdp::BrowserSettings>,
    vision: Option<crate::vision_tool::VisionSettings>,
    vision_route: Option<ModelRoute>,
    image_gen: Option<crate::image_gen::ImageGenSettings>,
    tts: Option<crate::tts_tool::TtsSettings>,
    stt: Option<crate::stt::SttSettings>,
    x_search: Option<crate::x_search::XSearchSettings>,
    root: PathBuf,
    profile: Option<PathBuf>,
    compression: Option<crate::compaction::CompactionSettings>,
    summarizer: Option<ModelRoute>,
    intent_ack_continuation: crate::stall_guards::IntentAckContinuation,
    terminal_env: Option<crate::terminal::TerminalSettings>,
    tools: crate::tool_policy::ToolPolicy,
    max_turns: u32,
    approval_timeout_secs: Option<u32>,
    terminal_approval_timeout_secs: Option<u32>,
    terminal_local: bool,
    keep_phone_numbers: bool,
    stall_guards: bool,
    clarify_timeout_secs: u32,
    delegate_depth: u32,
    image_input_mode_text: bool,
}

impl Detached {
    fn new(
        options: &TurnOptions<'_>,
        delegation: &Delegation,
        (route, fallbacks): (&ModelRoute, &[ModelRoute]),
        host: &BackgroundHost,
    ) -> Self {
        Self {
            // Children of background children work inside the calls of their parents.
            delegation: Delegation {
                background: None,
                ..delegation.clone()
            },
            host: host.clone(),
            route: route.clone(),
            fallbacks: fallbacks.to_vec(),
            scope: options.state_key().to_owned(),
            web: options.web.cloned(),
            browser: options.browser.cloned(),
            vision: options.vision.cloned(),
            vision_route: options.vision_route.cloned(),
            image_gen: options.image_gen.cloned(),
            tts: options.tts.cloned(),
            stt: options.stt.cloned(),
            x_search: options.x_search.cloned(),
            root: options.root.to_owned(),
            profile: options.profile.map(ToOwned::to_owned),
            compression: options.compression.cloned(),
            summarizer: options.summarizer.cloned(),
            intent_ack_continuation: options.intent_ack_continuation.clone(),
            terminal_env: options.terminal_env.cloned(),
            tools: options.tools.clone(),
            max_turns: options.max_turns,
            approval_timeout_secs: options.approval_timeout_secs,
            terminal_approval_timeout_secs: options.terminal_approval_timeout_secs,
            terminal_local: options.terminal_local,
            keep_phone_numbers: options.keep_phone_numbers,
            stall_guards: options.stall_guards,
            clarify_timeout_secs: options.clarify_timeout_secs,
            delegate_depth: options.delegate_depth,
            image_input_mode_text: options.image_input_mode_text,
        }
    }

    fn options(&self) -> TurnOptions<'_> {
        TurnOptions {
            mcp: self.host.mcp.as_deref(),
            web: self.web.as_ref(),
            browser: self.browser.as_ref(),
            memory: None,
            vision: self.vision.as_ref(),
            vision_route: self.vision_route.as_ref(),
            image_gen: self.image_gen.as_ref(),
            tts: self.tts.as_ref(),
            stt: self.stt.as_ref(),
            x_search: self.x_search.as_ref(),
            root: &self.root,
            profile: self.profile.as_deref(),
            session_id: None,
            single_query: false,
            max_turns: self.max_turns,
            approval_timeout_secs: self.approval_timeout_secs,
            terminal_approval_timeout_secs: self.terminal_approval_timeout_secs,
            terminal_local: self.terminal_local,
            compression: self.compression.as_ref(),
            summarizer: self.summarizer.as_ref(),
            compaction_guard: None,
            unfinished: None,
            keep_phone_numbers: self.keep_phone_numbers,
            stall_guards: self.stall_guards,
            intent_ack_continuation: &self.intent_ack_continuation,
            terminal_env: self.terminal_env.as_ref(),
            clarify_timeout_secs: self.clarify_timeout_secs,
            tools: &self.tools,
            journal: None,
            delegation: Some(&self.delegation),
            system_prompt_override: None,
            ephemeral_system_prompt: None,
            child: None,
            delegate_depth: self.delegate_depth,
            cancel_flag: None,
            steer_queue: None,
            user_queue: None,
            prefill: None,
            state_scope: Some(&self.scope),
            approval_policy: self.host.approval_policy.as_deref(),
            image_input_mode_text: self.image_input_mode_text,
            user_images: &[],
        }
    }

    async fn run(self, jobs: Vec<Job>) {
        let options = self.options();
        let family = family(
            &options,
            &self.delegation,
            &self.route,
            &self.fallbacks,
            true,
        );
        let results = run_jobs(jobs, &family).await;
        crate::background::report_subagents(
            &self.scope,
            &format!("Background subagents have finished:\n{results}"),
        );
    }
}

fn family<'a>(
    options: &'a TurnOptions<'a>,
    delegation: &'a Delegation,
    route: &'a ModelRoute,
    fallbacks: &'a [ModelRoute],
    background: bool,
) -> Family<'a> {
    Family {
        options,
        delegation,
        route: delegation.route.as_ref().unwrap_or(route),
        fallbacks: if delegation.route.is_some() {
            &[]
        } else {
            fallbacks
        },
        workspace: options
            .root
            .canonical()
            .unwrap_or_else(|_| options.root.to_path_buf())
            .display()
            .to_string(),
        session: options.state_key().to_owned(),
        background,
    }
}

/// Run `jobs` inside the call, or send them to the background and say so.
async fn dispatch(
    options: &TurnOptions<'_>,
    delegation: &Delegation,
    (route, fallbacks): (&ModelRoute, &[ModelRoute]),
    jobs: Vec<Job>,
    background: bool,
) -> Value {
    let Some(host) = delegation.background.as_ref().filter(|_| background) else {
        let family = family(options, delegation, route, fallbacks, false);
        return run_jobs(jobs, &family).await;
    };
    let started: Vec<Value> = jobs
        .iter()
        .map(|job| json!({"subagent_id": job.id, "goal": job.task.goal}))
        .collect();
    // They count as running from now on, before the task gets its first turn.
    for job in &jobs {
        delegation.register_live(job.id.clone(), job.task.goal.clone(), true);
    }
    let detached = Detached::new(options, delegation, (route, fallbacks), host);
    let task = tokio::spawn(detached.run(jobs)).abort_handle();
    {
        let mut registry = delegation
            .registry
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        registry.tasks.retain(|task| !task.is_finished());
        registry.tasks.push(task);
    }
    json!({
        "status": "running in the background",
        "subagents": started,
        "note": "Their results come in one message when all have finished. Do not wait or poll: finish what does not depend on them, say what is running, and end your turn."
    })
}

pub(crate) fn call<'a>(
    cx: &'a mut ToolContext<'_, '_>,
    arguments: &'a str,
) -> BoxFuture<'a, Value> {
    Box::pin(async move {
        let error = |text: &str| json!({"error": text});
        let Some(delegation) = cx.options.delegation else {
            return error("delegate_task requires a parent agent context.");
        };
        let args: Value = match serde_json::from_str(arguments) {
            Ok(Value::Object(map)) => Value::Object(map),
            _ => return error("delegate_task expects a JSON object."),
        };
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .map(|a| a.trim().to_lowercase())
            .unwrap_or_default();
        let subagent_id_arg = args.get("subagent_id").and_then(Value::as_str);
        let message_arg = args.get("message").and_then(Value::as_str);

        let background = args["background"] == true;
        if background && delegation.background.is_none() {
            return error("background=true is not available in this run. Leave it out: the call then returns the results.");
        }

        if matches!(action.as_str(), "list" | "steer" | "stop") {
            return handle_control_action(&action, subagent_id_arg, message_arg, delegation);
        }
        if action == "continue" {
            let sid = subagent_id_arg.map(str::trim).unwrap_or("");
            let msg = message_arg.map(str::trim).unwrap_or("");
            if sid.is_empty() || msg.is_empty() {
                return error(
                    "action='continue' requires subagent_id (a finished child of yours) and a non-empty 'message' (its next instruction).",
                );
            }
            if delegation.oneshot {
                return error(
                    "action='continue' is unavailable in one-shot sessions. Spawn a new task instead.",
                );
            }
            let depth = cx.options.delegate_depth;
            let max_spawn = delegation.settings.max_spawn_depth;
            if depth >= max_spawn {
                return error(&format!(
                    "Delegation depth limit reached (depth={depth}, max_spawn_depth={max_spawn})."
                ));
            }
            if let Err(message) = delegation.room_for(1, background) {
                return error(&message);
            }
            let (task, history) = match delegation.claim_finished(sid) {
                Ok(pair) => pair,
                Err(message) => return error(&message),
            };
            if let Err(message) = delegation.charge(1) {
                delegation.release_finished(sid, history);
                return error(&message);
            }
            let job = Job {
                id: sid.to_owned(),
                task,
                continued: Some((history, msg.to_owned())),
            };
            return dispatch(
                cx.options,
                delegation,
                (cx.route, cx.fallbacks),
                vec![job],
                background,
            )
            .await;
        }
        if !action.is_empty() && action != "spawn" {
            return error(&format!(
                "Unknown action '{action}'. Use spawn (default), list, steer, stop, or continue."
            ));
        }

        let depth = cx.options.delegate_depth;
        let max_spawn = delegation.settings.max_spawn_depth;
        if depth >= max_spawn {
            return error(&format!(
                "Delegation depth limit reached (depth={depth}, max_spawn_depth={max_spawn}). Raise delegation.max_spawn_depth in config.yaml if deeper nesting is required (no hard ceiling, but each level multiplies API cost)."
            ));
        }
        let tasks = match normalize(&args, delegation.settings.max_concurrent_children) {
            Ok(tasks) => tasks,
            Err(message) => return error(&message),
        };
        if args["tasks"].as_array().is_some_and(|tasks| {
            tasks.iter().any(|task| {
                task.get("images")
                    .is_some_and(|images| images.as_array().is_some_and(|a| !a.is_empty()))
            })
        }) {
            return error("delegate_task 'images' are not supported in this runtime: subagents cannot be given images.");
        }
        if let Err(message) = delegation.room_for(tasks.len(), background) {
            return error(&message);
        }
        if let Err(message) = delegation.charge(tasks.len() as u32) {
            return error(&message);
        }
        let jobs = tasks
            .into_iter()
            .map(|task| Job {
                id: delegation.allocate_id(),
                task,
                continued: None,
            })
            .collect();
        dispatch(
            cx.options,
            delegation,
            (cx.route, cx.fallbacks),
            jobs,
            background,
        )
        .await
    })
}

fn round2(duration: Duration) -> f64 {
    (duration.as_secs_f64() * 100.0).round() / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_model_is_told_when_children_end_with_the_call() {
        for background in [false, true] {
            let schema = schema(3, background);
            let text = schema["function"]["description"].as_str().unwrap();
            assert!(
                text.contains(WITHIN_THE_CALL) && text.contains("USE FOR"),
                "{text}"
            );
            assert_eq!(text.contains(IN_THE_BACKGROUND), background, "{text}");
            assert_eq!(text.contains(NOTHING_AFTER_THE_CALL), !background, "{text}");
            let offered = &schema["function"]["parameters"]["properties"]["background"];
            assert_eq!(offered.is_object(), background);
            for gone in ["later-result consumer", "terminal(background=True"] {
                assert!(!text.contains(gone), "{gone}: {text}");
            }
        }
    }

    #[test]
    fn background_children_of_all_calls_share_one_limit() {
        let settings = DelegationSettings {
            max_concurrent_children: 2,
            ..Default::default()
        };
        let scope = "bg-limit";
        let first = Delegation::new(settings.clone(), false).in_conversation(scope, None, None);
        first.register_live("sa_1".into(), "one".into(), true);
        first.register_live("sa_2".into(), "two".into(), false);
        // What is said to a child before it starts is not lost.
        assert!(first.steer_live("sa_1", "hurry"));
        let (_, steer) = first.register_live("sa_1".into(), "one".into(), true);
        assert_eq!(*steer.lock().unwrap(), ["hurry"]);
        // The next turn of the conversation knows them; only background children count.
        let next = Delegation::new(settings, false).in_conversation(scope, None, None);
        assert!(next.room_for(1, true).is_ok());
        assert!(next.room_for(2, true).unwrap_err().contains("over 2"));
        assert!(next.room_for(2, false).is_ok());
        assert_eq!(background_goals(scope), ["one"]);
        forget_conversation(scope);
        assert!(background_goals(scope).is_empty());
    }

    fn tasks(value: Value) -> Result<Vec<Task>, String> {
        normalize(&json!({"tasks": value}), 3)
    }

    #[test]
    fn task_lists_are_checked_with_the_reference_messages() {
        assert!(tasks(Value::Null)
            .unwrap_err()
            .starts_with("No tasks provided."));
        assert!(tasks(json!([]))
            .unwrap_err()
            .starts_with("No tasks provided."));
        assert_eq!(
            tasks(json!([{"context": "x"}])).unwrap_err(),
            "Task 0 is missing a 'goal'."
        );
        assert_eq!(
            tasks(json!(["go"])).unwrap_err(),
            "Task 0 must be an object, got str."
        );
        assert!(
            tasks(Value::Array(vec![json!({"goal": "one goal here"}); 4]))
                .unwrap_err()
                .starts_with("Too many tasks: 4 provided, but max_concurrent_children is 3.")
        );
        assert!(tasks(json!([{"goal": "todo"}]))
            .unwrap_err()
            .contains("placeholder goal"));
        // A short goal is fine alone and refused in a batch.
        assert!(tasks(json!([{"goal": "Fix tests"}])).is_ok());
        assert!(
            tasks(json!([{"goal": "Fix tests"}, {"goal": "Write the docs please"}]))
                .unwrap_err()
                .contains("too short")
        );
        // A batch may arrive as a JSON string.
        assert_eq!(
            tasks(json!("[{\"goal\": \"Fix the tests\"}]"))
                .unwrap()
                .len(),
            1
        );
        assert!(tasks(json!("{nope"))
            .unwrap_err()
            .starts_with("tasks must be a JSON array"));
    }

    #[test]
    fn the_task_message_puts_context_first_and_states_the_contract() {
        let plain = Task {
            goal: "Do it".into(),
            context: None,
            output_schema: None,
        };
        assert_eq!(child_task_message(&plain), "Do it");
        let with = Task {
            goal: "Do it".into(),
            context: Some("About x".into()),
            output_schema: Some(json!({"type": "object"})),
        };
        let text = child_task_message(&with);
        assert!(
            text.starts_with("CONTEXT:\nAbout x\n\nOUTPUT CONTRACT:"),
            "{text}"
        );
        assert!(text.ends_with("\n\nTASK:\nDo it"));
    }

    #[test]
    fn answers_are_validated_against_the_declared_schema() {
        let schema = json!({"type": "object", "required": ["name", "count"],
            "properties": {"name": {"type": "string"}, "count": {"type": "integer"},
                           "tags": {"type": "array", "items": {"type": "string"}}}});
        assert!(validate("{\"name\": \"a\", \"count\": 2}", &schema).is_empty());
        assert!(validate("```json\n{\"name\": \"a\", \"count\": 2}\n```", &schema).is_empty());
        assert!(validate("Here you go: {\"name\": \"a\", \"count\": 2} done", &schema).is_empty());
        let errors = validate("{\"name\": 5, \"tags\": [1]}", &schema);
        assert_eq!(errors.len(), 3, "{errors:?}");
        assert!(errors
            .iter()
            .any(|e| e.contains("'count' is a required property")));
        assert!(validate("not json", &schema)[0].starts_with("answer is not valid JSON"));
    }

    #[test]
    fn the_one_shot_budget_is_spent_once_and_then_refuses() {
        let limited = Delegation::new(DelegationSettings::default(), true);
        assert!(limited.charge(2).is_ok());
        let error = limited.charge(1).unwrap_err();
        assert!(
            error.contains("(2/2 subagents used; delegation.oneshot_max_children)"),
            "{error}"
        );
        // An interactive run is never charged.
        assert!(Delegation::new(DelegationSettings::default(), false)
            .charge(50)
            .is_ok());
    }

    #[test]
    fn a_child_is_refused_what_nobody_can_approve() {
        let request = |action, content: &str| ApprovalRequest {
            target: "/w".into(),
            content: content.into(),
            action,
            timeout_secs: 5,
            argv: None,
        };
        let ask = request(ApprovalAction::RunCommand, "make");
        assert!(matches!(
            answer_for_child(&ask, None, false),
            ApprovalDecision::Denied
        ));
        assert!(matches!(
            answer_for_child(&ask, None, true),
            ApprovalDecision::Approved
        ));
        let clarify = request(ApprovalAction::Clarify, "[]");
        assert!(matches!(
            answer_for_child(&clarify, None, true),
            ApprovalDecision::Unavailable
        ));

        // B1 regression: `answer_for_child` re-evaluates `policy.decide(&req)` on an argv request
        // whose display `content` is Debug-escaped; it must still see `Ask` (and Deny for a child
        // without auto_approve), never `Allow`.
        let default_policy =
            approval_policy::ApprovalPolicy::new(approval_policy::ApprovalSettings::default());
        let ps_argv_req = ApprovalRequest {
            target: "/w".into(),
            content: r#"powershell "ls\nRemove-Item -Recurse -Force C:\\x""#.into(),
            action: ApprovalAction::RunCommand,
            timeout_secs: 5,
            argv: Some(vec![
                "powershell".into(),
                "ls\nRemove-Item -Recurse -Force C:\\x".into(),
            ]),
        };
        assert_eq!(
            answer_for_child(&ps_argv_req, Some(&default_policy), false),
            ApprovalDecision::Denied,
            "Debug-escaped content must never trick answer_for_child into approving argv Ask"
        );
    }

    #[test]
    fn settings_read_the_delegation_section() {
        let config: serde_yaml::Value = serde_yaml::from_str(
            "delegation: {max_concurrent_children: 4, oneshot_max_children: 0, max_iterations: 30, subagent_auto_approve: true}",
        )
        .unwrap();
        let settings = DelegationSettings::from_config(&config, &std::collections::HashMap::new());
        assert_eq!(
            (
                settings.max_concurrent_children,
                settings.oneshot_max_children,
                settings.max_iterations,
                settings.subagent_auto_approve
            ),
            (4, 0, 30, true)
        );
        let default = DelegationSettings::from_config(
            &serde_yaml::Value::Null,
            &std::collections::HashMap::new(),
        );
        assert_eq!(
            (
                default.max_concurrent_children,
                default.oneshot_max_children,
                default.max_iterations
            ),
            (10, 2, 250)
        );
        let text = schema(4, false)["function"]["parameters"]["properties"]["tasks"]["description"]
            .to_string();
        assert!(text.contains("up to 4 for this user"), "{text}");
    }

    #[test]
    fn child_system_prompt_includes_rustpython_hint_when_enabled() {
        let with_rp = child_system_prompt("/tmp/ws", true);
        assert!(with_rp.contains(crate::system_prompt::RUSTPYTHON_RUNTIME_HINT));
        let without_rp = child_system_prompt("/tmp/ws", false);
        assert!(!without_rp.contains(crate::system_prompt::RUSTPYTHON_RUNTIME_HINT));
    }
}
