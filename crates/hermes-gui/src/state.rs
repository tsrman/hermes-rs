//! Pure UI state model for `hermes-gui` (unit-testable without a display server).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use hermes_runtime::context_refs::{cached_skill_commands_nonblocking, complete_at_references};

use hermes_runtime::local_owner::{
    ActiveTurnSummary, ProfileEntry, SequencedTurnEvent, SessionSummary, TranscriptItem,
    TurnStreamEvent,
};
use hermes_runtime::turn::{ApprovalAction, ApprovalDecision, ApprovalRequest};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::editor::TextBuffer;
use crate::workspace::AttachedFile;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ToolCardState {
    Running,
    Succeeded,
    Failed,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FeedRow {
    User(String),
    Assistant {
        text: String,
        media_paths: Vec<PathBuf>,
    },
    Tool {
        name: String,
        detail: Option<String>,
        summary: Option<String>,
        live_output: Vec<String>,
        media_paths: Vec<PathBuf>,
        state: ToolCardState,
    },
    /// The last lines of what the model thought before a tool call.
    Thought(String),
    Notice {
        is_error: bool,
        text: String,
    },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct ClarifyQuestionItem {
    pub qid: String,
    pub question: String,
    pub choices: Option<Vec<String>>,
    #[serde(default)]
    pub multi_select: bool,
}

#[derive(Clone, Debug)]
pub struct PendingClarify {
    pub turn_id: String,
    pub approval_id: u64,
    pub questions: Vec<ClarifyQuestionItem>,
    pub active_index: usize,
    /// Selected choice labels per `qid` (single or multi-select).
    pub selected: BTreeMap<String, BTreeSet<String>>,
    /// Freeform / custom text per `qid`.
    pub custom_answers: BTreeMap<String, TextBuffer>,
}

impl PendingClarify {
    pub fn from_request(turn_id: String, approval_id: u64, raw_json: &str) -> Option<Self> {
        let questions: Vec<ClarifyQuestionItem> = serde_json::from_str(raw_json).ok()?;
        if questions.is_empty() {
            return None;
        }
        let mut custom_answers = BTreeMap::new();
        for q in &questions {
            custom_answers.insert(q.qid.clone(), TextBuffer::new());
        }
        Some(Self {
            turn_id,
            approval_id,
            questions,
            active_index: 0,
            selected: BTreeMap::new(),
            custom_answers,
        })
    }

    pub fn active_buffer_mut(&mut self) -> Option<&mut TextBuffer> {
        let qid = self.questions.get(self.active_index)?.qid.clone();
        Some(self.custom_answers.entry(qid).or_default())
    }

    pub fn toggle_choice(&mut self, qid: &str, choice: &str, multi_select: bool) {
        let entry = self.selected.entry(qid.to_owned()).or_default();
        if multi_select {
            if !entry.remove(choice) {
                entry.insert(choice.to_owned());
            }
        } else {
            entry.clear();
            entry.insert(choice.to_owned());
        }
    }

    pub fn build_submitted_decision(&self) -> ApprovalDecision {
        let mut answers = serde_json::Map::new();
        for q in &self.questions {
            let custom = self
                .custom_answers
                .get(&q.qid)
                .map(|b| b.as_str().trim())
                .unwrap_or("");
            let chosen = self.selected.get(&q.qid);
            let value = if q.multi_select {
                let mut list: Vec<Value> = chosen
                    .into_iter()
                    .flatten()
                    .map(|c| Value::String(c.clone()))
                    .collect();
                if !custom.is_empty() {
                    list.push(Value::String(custom.to_owned()));
                }
                if list.is_empty() {
                    Value::Null
                } else {
                    Value::Array(list)
                }
            } else if !custom.is_empty() {
                Value::String(custom.to_owned())
            } else if let Some(first) = chosen.and_then(|set| set.iter().next()) {
                Value::String(first.clone())
            } else {
                Value::Null
            };
            answers.insert(q.qid.clone(), value);
        }
        ApprovalDecision::Answered(
            json!({
                "answers": answers,
                "outcome": "submitted",
            })
            .to_string(),
        )
    }

    pub fn build_cancelled_decision() -> ApprovalDecision {
        ApprovalDecision::Answered(
            json!({
                "answers": {},
                "outcome": "cancelled",
                "notice": "User cancelled the clarification prompt.",
            })
            .to_string(),
        )
    }
}

#[derive(Clone, Debug)]
pub struct PendingApproval {
    pub turn_id: String,
    pub approval_id: u64,
    pub request: ApprovalRequest,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CompletionItem {
    pub replacement: String,
    pub display: String,
    pub detail: String,
    pub at_start: Option<usize>,
}

const GUI_SLASH_COMMANDS: &[(&str, &str)] = &[
    ("/help", "show commands & @ / ! shortcuts"),
    (
        "/cd",
        "switch project working directory (or open folder picker)",
    ),
    ("/attach", "attach file(s) to message / copy into workspace"),
    (
        "/browser",
        "connect or manage local CDP browser (connect [--launch] | status | disconnect)",
    ),
    (
        "/mcp",
        "list, reload, enable, or disable MCP servers (list | reload | enable <name> | disable <name>)",
    ),
    ("/setup", "open profile setup & provider settings"),
    ("/new", "start a new conversation"),
    ("/reset", "alias for /new"),
    ("/clear", "clear the visible chat feed"),
    ("/undo", "roll back the last exchange in this session"),
    ("/skills", "list or search installed skills"),
    ("/yolo", "toggle auto-approve mode"),
];

#[derive(Clone, Debug)]
pub struct GuiState {
    pub active_profile: PathBuf,
    pub workspace_dir: Option<PathBuf>,
    pub show_all_project_sessions: bool,
    pub profiles: Vec<ProfileEntry>,
    pub sessions: Vec<SessionSummary>,
    pub workspace_path_input: TextBuffer,
    pub search_input: TextBuffer,
    pub selected_session_id: Option<String>,
    pub selected_session_title: Option<String>,
    pub confirm_delete_session_id: Option<String>,
    pub feed: Vec<FeedRow>,
    pub live_reasoning: Vec<String>,
    pub live_reasoning_partial: String,
    pub active_turn_id: Option<String>,
    pub active_tool_starts: std::collections::HashMap<String, std::time::Instant>,
    pub last_seq: u64,
    pub streaming: bool,
    pub loading_session: bool,
    pub reload_after_gap: bool,
    resume_any_on_connect: bool,
    pub pending_approval: Option<PendingApproval>,
    pub pending_clarify: Option<PendingClarify>,
    pub composer_input: TextBuffer,
    pub prompt_history: Vec<String>,
    pub history_pos: Option<usize>,
    pub draft_before_history: String,
    pub attachments: Vec<AttachedFile>,
    pub palette_index: usize,
    pub palette_dismissed: bool,
    pub yolo: bool,
    pub owner_connected: bool,
    pub status_message: String,
}

impl GuiState {
    pub fn new(active_profile: PathBuf) -> Self {
        let prompt_history = hermes_cli::load_prompt_history(Some(&active_profile));
        Self {
            active_profile,
            workspace_dir: None,
            show_all_project_sessions: false,
            profiles: Vec::new(),
            sessions: Vec::new(),
            workspace_path_input: TextBuffer::new(),
            search_input: TextBuffer::new(),
            selected_session_id: None,
            selected_session_title: None,
            confirm_delete_session_id: None,
            feed: Vec::new(),
            live_reasoning: Vec::new(),
            live_reasoning_partial: String::new(),
            active_turn_id: None,
            active_tool_starts: std::collections::HashMap::new(),
            last_seq: 0,
            streaming: false,
            loading_session: false,
            reload_after_gap: false,
            resume_any_on_connect: true,
            pending_approval: None,
            pending_clarify: None,
            composer_input: TextBuffer::new(),
            prompt_history,
            history_pos: None,
            draft_before_history: String::new(),
            attachments: Vec::new(),
            palette_index: 0,
            palette_dismissed: false,
            yolo: false,
            owner_connected: false,
            status_message: "Connecting to local session owner...".into(),
        }
    }

    pub fn record_prompt(&mut self, entry: &str) {
        hermes_cli::record_prompt_history_for_project(
            Some(&self.active_profile),
            self.workspace_dir.as_deref(),
            &mut self.prompt_history,
            entry,
        );
        self.reset_history_nav();
    }

    pub fn reset_history_nav(&mut self) {
        self.history_pos = None;
        self.draft_before_history.clear();
    }

    /// Handle `Up` in the composer: move across multiline text when not browsing history,
    /// otherwise cycle backwards through saved prompt history (preserving the current draft).
    pub fn history_up(&mut self, extend_selection: bool) -> bool {
        if extend_selection {
            return self.composer_input.move_line_up(true);
        }
        if self.history_pos.is_none() && self.composer_input.has_line_above() {
            return self.composer_input.move_line_up(false);
        }
        if self.prompt_history.is_empty() {
            return false;
        }
        let next_idx = match self.history_pos {
            None => {
                self.draft_before_history = self.composer_input.as_str().to_owned();
                self.prompt_history.len() - 1
            }
            Some(i) => i.saturating_sub(1),
        };
        self.history_pos = Some(next_idx);
        let entry = self.prompt_history[next_idx].clone();
        self.composer_input.set_text(&entry);
        self.palette_dismissed = true;
        self.palette_index = 0;
        true
    }

    /// Handle `Down` in the composer: cycle forward through prompt history (restoring the saved
    /// draft past the newest entry), or move down a line in multiline input.
    pub fn history_down(&mut self, extend_selection: bool) -> bool {
        if extend_selection {
            return self.composer_input.move_line_down(true);
        }
        if let Some(i) = self.history_pos {
            if i + 1 < self.prompt_history.len() {
                self.history_pos = Some(i + 1);
                let entry = self.prompt_history[i + 1].clone();
                self.composer_input.set_text(&entry);
                self.palette_dismissed = true;
            } else {
                self.history_pos = None;
                let draft = std::mem::take(&mut self.draft_before_history);
                self.composer_input.set_text(&draft);
                self.palette_dismissed = false;
            }
            self.palette_index = 0;
            return true;
        }
        if self.composer_input.has_line_below() {
            return self.composer_input.move_line_down(false);
        }
        false
    }

    pub fn set_workspace_path_text(&mut self, path: &Path) {
        let simplified = hermes_runtime::paths::normalize_project_dir(path);
        let changed = self.workspace_dir.as_deref() != Some(simplified.as_path());
        self.workspace_dir = Some(simplified.clone());
        self.workspace_path_input.clear();
        let display = simplified.display().to_string();
        self.workspace_path_input.insert_str(&display);
        if changed {
            self.prompt_history = hermes_cli::load_prompt_history_for_project(
                Some(&self.active_profile),
                Some(&simplified),
            );
            self.reset_history_nav();
        }
    }

    pub fn add_attachment(&mut self, att: AttachedFile) -> bool {
        if self.attachments.iter().any(|a| a.rel_path == att.rel_path) {
            return false;
        }
        self.attachments.push(att);
        true
    }

    pub fn remove_attachment(&mut self, index: usize) {
        if index < self.attachments.len() {
            self.attachments.remove(index);
        }
    }

    /// Compute `@` context-reference or `/` command+skill completions for the composer.
    pub fn compute_completions(&self, root: &Path) -> Option<(&'static str, Vec<CompletionItem>)> {
        if self.streaming
            || self.pending_approval.is_some()
            || self.pending_clarify.is_some()
            || self.palette_dismissed
        {
            return None;
        }
        let text = self.composer_input.as_str();
        let cursor = self.composer_input.cursor();
        if let Some((at_start, token)) = active_at_token(text, cursor) {
            let items: Vec<CompletionItem> = complete_at_references(root, token, 8)
                .into_iter()
                .map(|c| CompletionItem {
                    replacement: c.replacement,
                    display: c.display,
                    detail: c.detail,
                    at_start: Some(at_start),
                })
                .collect();
            if !items.is_empty() {
                return Some((
                    "Context (@file / @folder / @diff) — Tab or click to insert",
                    items,
                ));
            }
        }
        if text.starts_with('/') && !text.contains(char::is_whitespace) {
            let lower = text.to_ascii_lowercase();
            let mut items: Vec<CompletionItem> = GUI_SLASH_COMMANDS
                .iter()
                .filter(|(cmd, _)| cmd.starts_with(&lower))
                .map(|(cmd, desc)| CompletionItem {
                    replacement: (*cmd).to_owned(),
                    display: (*cmd).to_owned(),
                    detail: (*desc).to_owned(),
                    at_start: None,
                })
                .collect();
            let skill_needle = &lower[1..];
            for skill in cached_skill_commands_nonblocking(Some(&self.active_profile)) {
                if skill_needle.is_empty() || skill.name.starts_with(skill_needle) {
                    let slash = format!("/{}", skill.name);
                    if !items.iter().any(|i| i.replacement == slash) {
                        items.push(CompletionItem {
                            replacement: slash.clone(),
                            display: slash,
                            detail: format!("[skill] {}", skill.description),
                            at_start: None,
                        });
                    }
                }
            }
            if !items.is_empty() {
                return Some(("Commands & Skills — Tab to complete, Enter to run", items));
            }
        }
        None
    }

    /// Insert a selected `@` or `/` completion into the composer.
    pub fn insert_completion(&mut self, item: &CompletionItem) {
        if let Some(at_start) = item.at_start {
            let mut text = item.replacement.clone();
            if !text.ends_with(':') {
                text.push(' ');
            }
            self.composer_input.replace_range_to_cursor(at_start, &text);
        } else {
            self.composer_input.clear();
            let mut text = item.replacement.clone();
            if matches!(
                text.as_str(),
                "/skills" | "/cd" | "/attach" | "/browser" | "/mcp"
            ) || item.detail.starts_with("[skill]")
            {
                text.push(' ');
            }
            self.composer_input.insert_str(&text);
        }
        self.palette_index = 0;
        self.palette_dismissed = false;
        self.reset_history_nav();
    }

    pub fn reset_for_profile(&mut self, profile: PathBuf) {
        self.prompt_history = hermes_cli::load_prompt_history_for_project(
            Some(&profile),
            self.workspace_dir.as_deref(),
        );
        self.reset_history_nav();
        self.active_profile = profile;
        self.sessions.clear();
        self.start_new_chat();
        self.resume_any_on_connect = true;
        self.composer_input.clear();
        self.search_input.clear();
        self.yolo = false;
        self.owner_connected = false;
        self.status_message = "Switching profile...".into();
    }

    pub fn start_new_chat(&mut self) {
        self.loading_session = false;
        self.reload_after_gap = false;
        self.resume_any_on_connect = false;
        self.selected_session_id = None;
        self.selected_session_title = None;
        self.confirm_delete_session_id = None;
        self.feed.clear();
        self.attachments.clear();
        self.active_turn_id = None;
        self.active_tool_starts.clear();
        self.last_seq = 0;
        self.streaming = false;
        self.pending_approval = None;
        self.pending_clarify = None;
        self.status_message = "New conversation".into();
    }

    pub fn select_session(&mut self, id: String) {
        self.start_new_chat();
        self.selected_session_id = Some(id);
        self.loading_session = true;
        self.status_message = "Loading session...".into();
    }

    pub fn handle_session_deleted(&mut self, session_id: &str) {
        self.sessions.retain(|s| s.id != session_id);
        if self.confirm_delete_session_id.as_deref() == Some(session_id) {
            self.confirm_delete_session_id = None;
        }
        if self.selected_session_id.as_deref() == Some(session_id) {
            self.start_new_chat();
        }
        self.status_message = format!("Deleted session {session_id}");
    }

    pub fn load_transcript(
        &mut self,
        session: SessionSummary,
        items: Vec<TranscriptItem>,
        active_turn_id: Option<String>,
    ) {
        self.loading_session = false;
        self.reload_after_gap = false;
        self.resume_any_on_connect = false;
        self.selected_session_id = Some(session.id.clone());
        self.selected_session_title = session.title.clone();
        self.feed.clear();
        for item in items {
            match item.role.as_str() {
                "user" => self.feed.push(FeedRow::User(item.content)),
                "assistant" if !item.content.trim().is_empty() => {
                    let media_paths = extract_media_image_paths(
                        &item.content,
                        &self.active_profile,
                        self.workspace_dir.as_deref(),
                    );
                    self.feed.push(FeedRow::Assistant {
                        text: item.content,
                        media_paths,
                    });
                }
                "tool" => {
                    let (state, summary) = summarize_tool_payload(&item.content);
                    let media_paths = extract_tool_media_image_paths(
                        &item.content,
                        &self.active_profile,
                        self.workspace_dir.as_deref(),
                    );
                    self.feed.push(FeedRow::Tool {
                        name: item.tool_name.unwrap_or_else(|| "tool".into()),
                        detail: None,
                        summary: Some(summary),
                        live_output: Vec::new(),
                        media_paths,
                        state,
                    });
                }
                _ => {}
            }
        }
        self.pending_approval = None;
        self.pending_clarify = None;
        if let Some(tid) = active_turn_id {
            self.active_turn_id = Some(tid);
            self.last_seq = 0;
            self.streaming = true;
            self.status_message = "Reattaching to active turn...".into();
        } else {
            self.active_turn_id = None;
            self.last_seq = 0;
            self.streaming = false;
            self.status_message = format!("Loaded session {}", session.id);
        }
    }

    pub fn note_active_turns(&mut self, turns: &[ActiveTurnSummary]) -> Option<(String, u64)> {
        if self.loading_session || (self.streaming && self.active_turn_id.is_none()) {
            return None;
        }
        let running = turns.iter().find(|t| {
            !t.finished
                && if let Some(turn_id) = &self.active_turn_id {
                    &t.turn_id == turn_id
                } else if self.selected_session_id.is_some() {
                    t.session_id == self.selected_session_id
                } else {
                    self.resume_any_on_connect
                }
        })?;
        self.resume_any_on_connect = false;
        if self.active_turn_id.as_deref() == Some(running.turn_id.as_str()) {
            return Some((running.turn_id.clone(), self.last_seq));
        }
        self.active_turn_id = Some(running.turn_id.clone());
        if self.selected_session_id.is_none() {
            self.selected_session_id = running.session_id.clone();
        }
        self.last_seq = 0;
        self.streaming = true;
        self.status_message = format!("Resumed stream for {}", running.turn_id);
        Some((running.turn_id.clone(), 0))
    }

    /// Move the last lines of what the model thought into the feed, if the settings ask for it.
    fn keep_thought(&mut self) {
        let mut thought = std::mem::take(&mut self.live_reasoning);
        let partial = std::mem::take(&mut self.live_reasoning_partial);
        if !partial.trim().is_empty() {
            thought.push(partial.trim().to_owned());
        }
        if thought.is_empty()
            || !hermes_runtime::config::shows_reasoning(Some(&self.active_profile))
        {
            return;
        }
        let hidden = thought.len().saturating_sub(3);
        self.feed
            .push(FeedRow::Thought(thought.split_off(hidden).join("\n")));
    }

    /// Apply one sequenced event from the local owner, ignoring duplicates on reconnect.
    pub fn apply_turn_event(&mut self, turn_id: &str, ev: SequencedTurnEvent) -> bool {
        if self.active_turn_id.as_deref() != Some(turn_id) || ev.seq <= self.last_seq {
            return false;
        }
        self.last_seq = ev.seq;
        match ev.event {
            TurnStreamEvent::ReplayGap {
                session_id,
                pending_approval,
            } => {
                self.selected_session_id = session_id;
                self.reload_after_gap = true;
                self.pending_approval = None;
                self.pending_clarify = None;
                self.feed.push(FeedRow::Notice {
                    is_error: false,
                    text: "Some live output expired. The saved conversation will reload when the turn ends.".into(),
                });
                if let Some((id, request)) = pending_approval {
                    self.show_approval(turn_id, id, request);
                }
            }
            TurnStreamEvent::TextDelta { text } => {
                if !text.trim().is_empty() {
                    self.keep_thought();
                }
                if let Some(FeedRow::Assistant { text: existing, .. }) = self.feed.last_mut() {
                    existing.push_str(&text);
                } else {
                    let trimmed = text.trim_start_matches(['\r', '\n']);
                    if !trimmed.trim().is_empty() {
                        self.feed.push(FeedRow::Assistant {
                            text: trimmed.to_owned(),
                            media_paths: Vec::new(),
                        });
                    }
                }
            }
            TurnStreamEvent::ReasoningDelta { text } => {
                push_rolling_lines(
                    &mut self.live_reasoning,
                    &mut self.live_reasoning_partial,
                    &text,
                    3,
                );
            }
            TurnStreamEvent::Status { text } => {
                self.status_message = text;
            }
            TurnStreamEvent::SessionAssigned { session_id } => {
                self.selected_session_id = Some(session_id.clone());
                self.status_message = format!("Session {session_id}");
            }
            TurnStreamEvent::ToolStarted { name, detail } => {
                self.refresh_last_assistant_media();
                self.keep_thought();
                self.active_tool_starts
                    .insert(name.clone(), std::time::Instant::now());
                self.feed.push(FeedRow::Tool {
                    name,
                    detail,
                    summary: None,
                    live_output: Vec::new(),
                    media_paths: Vec::new(),
                    state: ToolCardState::Running,
                });
            }
            TurnStreamEvent::ToolMedia { name, path } => {
                if let Some(candidate) = resolve_safe_media_image_path(
                    &path,
                    &self.active_profile,
                    self.workspace_dir.as_deref(),
                ) {
                    if let Some(FeedRow::Tool { media_paths, .. }) =
                        self.feed.iter_mut().rev().find(|row| {
                            matches!(
                                row,
                                FeedRow::Tool {
                                    name: n,
                                    state: ToolCardState::Running,
                                    ..
                                } if n == &name
                            )
                        })
                    {
                        if media_paths.len() < 4 && !media_paths.contains(&candidate) {
                            media_paths.push(candidate);
                        }
                    }
                }
            }
            TurnStreamEvent::ToolOutput { name, text } => {
                if let Some(FeedRow::Tool { live_output, .. }) =
                    self.feed.iter_mut().rev().find(|row| {
                        matches!(
                            row,
                            FeedRow::Tool {
                                name: n,
                                state: ToolCardState::Running,
                                ..
                            } if n == &name
                        )
                    })
                {
                    let mut partial = String::new();
                    push_rolling_lines(live_output, &mut partial, &text, 3);
                    let trimmed = partial.trim();
                    if !trimmed.is_empty() {
                        live_output.push(trimmed.to_owned());
                        if live_output.len() > 3 {
                            live_output.drain(..live_output.len() - 3);
                        }
                    }
                }
            }
            TurnStreamEvent::ToolFinished {
                name,
                succeeded,
                summary,
            } => {
                self.active_tool_starts.remove(&name);
                let target_state = if succeeded {
                    ToolCardState::Succeeded
                } else {
                    ToolCardState::Failed
                };
                if let Some(FeedRow::Tool {
                    summary: slot,
                    live_output,
                    state,
                    ..
                }) = self.feed.iter_mut().rev().find(|row| {
                    matches!(
                        row,
                        FeedRow::Tool {
                            name: n,
                            state: ToolCardState::Running,
                            ..
                        } if n == &name
                    )
                }) {
                    *slot = summary;
                    live_output.clear();
                    *state = target_state;
                } else {
                    self.feed.push(FeedRow::Tool {
                        name,
                        detail: None,
                        summary,
                        live_output: Vec::new(),
                        media_paths: Vec::new(),
                        state: target_state,
                    });
                }
            }
            TurnStreamEvent::ApprovalRequired {
                approval_id,
                request,
            } => {
                self.show_approval(turn_id, approval_id, request);
            }
            TurnStreamEvent::ApprovalResolved { approval_id } => {
                if self
                    .pending_approval
                    .as_ref()
                    .is_some_and(|p| p.approval_id == approval_id)
                {
                    self.pending_approval = None;
                    self.status_message = "Approval sent; continuing...".into();
                }
                if self
                    .pending_clarify
                    .as_ref()
                    .is_some_and(|p| p.approval_id == approval_id)
                {
                    self.pending_clarify = None;
                    self.status_message = "Answer sent; continuing...".into();
                }
            }
            TurnStreamEvent::Error { message } => {
                self.feed.push(FeedRow::Notice {
                    is_error: true,
                    text: message.clone(),
                });
                self.status_message = message;
            }
            TurnStreamEvent::Done {
                exit_code,
                cancelled,
            } => {
                self.refresh_last_assistant_media();
                self.streaming = false;
                self.live_reasoning.clear();
                self.live_reasoning_partial.clear();
                self.pending_approval = None;
                self.pending_clarify = None;
                self.active_turn_id = None;
                self.active_tool_starts.clear();
                self.status_message = if cancelled {
                    "Turn cancelled.".into()
                } else if exit_code == 0 {
                    "Ready".into()
                } else {
                    format!("Turn ended with exit code {exit_code}")
                };
            }
        }
        true
    }

    fn show_approval(&mut self, turn_id: &str, approval_id: u64, request: ApprovalRequest) {
        if request.action == ApprovalAction::Clarify {
            if let Some(clarify) =
                PendingClarify::from_request(turn_id.to_owned(), approval_id, &request.content)
            {
                self.pending_clarify = Some(clarify);
                self.pending_approval = None;
                self.status_message = "Hermes has a question for you...".into();
                return;
            }
        }
        self.pending_clarify = None;
        self.pending_approval = Some(PendingApproval {
            turn_id: turn_id.to_owned(),
            approval_id,
            request,
        });
        self.status_message = "Waiting for your approval...".into();
    }

    fn refresh_last_assistant_media(&mut self) {
        if let Some(FeedRow::Assistant { text, media_paths }) = self.feed.last_mut() {
            *media_paths = extract_media_image_paths(
                text,
                &self.active_profile,
                self.workspace_dir.as_deref(),
            );
        }
    }
}

fn active_at_token(input: &str, cursor: usize) -> Option<(usize, &str)> {
    let before = input.get(..cursor)?;
    let start = before.rfind(char::is_whitespace).map_or(0, |idx| {
        idx + before[idx..].chars().next().map_or(1, char::len_utf8)
    });
    let token = &before[start..];
    token.starts_with('@').then_some((start, token))
}

fn truncate_preview(text: &str, max_chars: usize) -> String {
    let single = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if single.chars().count() <= max_chars {
        single
    } else {
        let mut s: String = single.chars().take(max_chars).collect();
        s.push('…');
        s
    }
}

fn is_renderable_image_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp"
            )
        })
}

fn is_unc_or_network_path(raw: &str) -> bool {
    let basic = raw.starts_with("\\\\")
        || raw.starts_with("//")
        || raw.starts_with("\\/")
        || raw.starts_with("/\\")
        || raw.contains("://");
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        basic
            || matches!(
                Path::new(raw).components().next(),
                Some(Component::Prefix(prefix))
                    if matches!(
                        prefix.kind(),
                        Prefix::UNC(..) | Prefix::VerbatimUNC(..) | Prefix::DeviceNS(..)
                    )
            )
    }
    #[cfg(not(windows))]
    {
        basic
    }
}

/// Resolve and validate a `MEDIA:` image path once before caching it on a feed row.
/// Rejects UNC / `//` / URI paths before touching the filesystem, and only permits regular image
/// files canonicalizing inside `<profile>/cache/images` or the active workspace directory.
pub fn resolve_safe_media_image_path(
    raw: &str,
    profile: &Path,
    workdir: Option<&Path>,
) -> Option<PathBuf> {
    let clean = raw.trim();
    if clean.is_empty()
        || clean.bytes().any(|b| b == 0 || b == b'\r' || b == b'\n')
        || is_unc_or_network_path(clean)
    {
        return None;
    }
    let raw_path = PathBuf::from(clean);
    if !is_renderable_image_path(&raw_path) {
        return None;
    }
    let candidate = if raw_path.is_absolute() {
        raw_path
    } else {
        workdir?.join(&raw_path)
    };
    if is_unc_or_network_path(&candidate.to_string_lossy()) {
        return None;
    }
    let mut allowed_roots = Vec::with_capacity(2);
    if let Ok(canon_cache) = std::fs::canonicalize(profile.join("cache").join("images")) {
        allowed_roots.push(canon_cache);
    }
    if let Some(ws) = workdir {
        if let Ok(canon_ws) = std::fs::canonicalize(ws) {
            allowed_roots.push(canon_ws);
        }
    }
    if allowed_roots.is_empty() {
        return None;
    }
    let canon = std::fs::canonicalize(&candidate).ok()?;
    let canon_str = canon.to_string_lossy();
    if canon_str.starts_with(r"\\?\UNC\") || !canon.is_file() {
        return None;
    }
    allowed_roots
        .iter()
        .any(|root| canon.starts_with(root))
        .then_some(canon)
}

/// Extract safe local image file paths referenced by `MEDIA:<path>` lines in tool outputs or
/// assistant replies, restricted to `<profile>/cache/images` and `workdir`.
pub fn extract_media_image_paths(
    text: &str,
    profile: &Path,
    workdir: Option<&Path>,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim().trim_matches(['`', '"', '\'', '*', '_']);
        if let Some(raw_path) = trimmed.strip_prefix("MEDIA:") {
            let clean = raw_path
                .trim()
                .trim_end_matches(['`', '"', '\'', ',', ';', ')']);
            if let Some(path) = resolve_safe_media_image_path(clean, profile, workdir) {
                if !out.contains(&path) {
                    out.push(path);
                    if out.len() >= 4 {
                        break;
                    }
                }
            }
        }
    }
    out
}

fn extract_tool_media_image_paths(
    content: &str,
    profile: &Path,
    workdir: Option<&Path>,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut push_from_text = |text: &str| {
        for path in extract_media_image_paths(text, profile, workdir) {
            if out.len() < 4 && !out.contains(&path) {
                out.push(path);
            }
        }
    };
    if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(content) {
        for key in ["result", "media", "output", "stdout"] {
            if let Some(s) = obj.get(key).and_then(Value::as_str) {
                push_from_text(s);
            }
        }
        if let Some(shots) = obj.get("screenshots").and_then(Value::as_array) {
            for item in shots {
                if let Some(s) = item.as_str() {
                    if let Some(path) = resolve_safe_media_image_path(s, profile, workdir) {
                        if out.len() < 4 && !out.contains(&path) {
                            out.push(path);
                        }
                    }
                }
            }
        }
    } else {
        push_from_text(content);
    }
    out
}

fn summarize_tool_payload(content: &str) -> (ToolCardState, String) {
    if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(content) {
        let error_text = obj
            .get("error")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let status = obj.get("status").and_then(Value::as_str).unwrap_or("");
        let failed = error_text.is_some()
            || obj.get("success") == Some(&Value::Bool(false))
            || matches!(
                status,
                "error"
                    | "timeout"
                    | "approval_denied"
                    | "approval_unavailable"
                    | "approval_timeout"
                    | "backend_unavailable"
            )
            || obj
                .get("exit_code")
                .and_then(Value::as_i64)
                .is_some_and(|code| code != 0);

        if failed {
            fn pick_line(s: &str) -> &str {
                if s.contains("Traceback (most recent call last):") {
                    s.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or(s)
                } else {
                    s.lines().find(|l| !l.trim().is_empty()).unwrap_or(s)
                }
            }
            let code = obj.get("exit_code").and_then(Value::as_i64);
            let headline = error_text
                .map(pick_line)
                .or_else(|| {
                    obj.get("traceback")
                        .and_then(Value::as_str)
                        .and_then(|tb| tb.lines().rev().find(|l| !l.trim().is_empty()))
                })
                .or_else(|| {
                    obj.get("stderr")
                        .or_else(|| obj.get("output"))
                        .or_else(|| obj.get("stdout"))
                        .and_then(Value::as_str)
                        .map(pick_line)
                });
            let reason = if let Some(h) = headline.filter(|s| !s.trim().is_empty()) {
                let clipped = truncate_preview(h, 160);
                if let Some(c) = code {
                    format!("exit {c} · {clipped}")
                } else {
                    clipped
                }
            } else if !status.is_empty() {
                status.replace('_', " ")
            } else if let Some(c) = code {
                format!("exit {c}")
            } else {
                truncate_preview(content, 120)
            };
            return (ToolCardState::Failed, reason);
        }

        if let Some(out) = obj
            .get("output")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return (ToolCardState::Succeeded, truncate_preview(out, 120));
        }
        if let Some(n) = obj.get("total_available").and_then(Value::as_u64) {
            return (ToolCardState::Succeeded, format!("{n} matching tool(s)"));
        }
        if !status.is_empty() {
            return (ToolCardState::Succeeded, status.to_owned());
        }
    }
    (ToolCardState::Succeeded, truncate_preview(content, 120))
}

fn push_rolling_lines(
    lines: &mut Vec<String>,
    partial: &mut String,
    chunk: &str,
    max_lines: usize,
) {
    let max_lines = max_lines.max(1);
    for ch in chunk.chars() {
        match ch {
            '\n' => {
                let cleaned = partial.trim();
                if !cleaned.is_empty() {
                    lines.push(cleaned.to_owned());
                    if lines.len() > max_lines {
                        let excess = lines.len() - max_lines;
                        lines.drain(..excess);
                    }
                }
                partial.clear();
            }
            '\r' => partial.clear(),
            c if !c.is_control() && partial.len() < 400 => {
                partial.push(c);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abandoned_turn_events_cannot_change_a_new_chat() {
        let mut state = GuiState::new(PathBuf::from("/profile"));
        state.active_turn_id = Some("old".into());
        state.start_new_chat();
        state.apply_turn_event(
            "old",
            SequencedTurnEvent {
                seq: 1,
                event: TurnStreamEvent::SessionAssigned {
                    session_id: "old-session".into(),
                },
            },
        );
        assert_eq!(state.selected_session_id, None);
        assert_eq!(state.last_seq, 0);
    }

    #[test]
    fn reconnect_to_selected_session_ignores_unrelated_running_turns() {
        let mut state = GuiState::new(PathBuf::from("/profile"));
        state.selected_session_id = Some("mine".into());
        let other = ActiveTurnSummary {
            turn_id: "unrelated".into(),
            session_id: Some("other".into()),
            query: String::new(),
            latest_seq: 10,
            finished: false,
            has_pending_approval: false,
        };
        assert_eq!(state.note_active_turns(&[other]), None);
        assert!(state.active_turn_id.is_none());
    }

    #[test]
    fn reconnect_deduplicates_sequence_and_restores_pending_approval() {
        let mut st = GuiState::new(PathBuf::from("/tmp/p1"));
        st.active_turn_id = Some("turn-1".into());
        st.streaming = true;

        let ev1 = SequencedTurnEvent {
            seq: 1,
            event: TurnStreamEvent::TextDelta {
                text: "Hello ".into(),
            },
        };
        let ev2 = SequencedTurnEvent {
            seq: 2,
            event: TurnStreamEvent::ApprovalRequired {
                approval_id: 7,
                request: ApprovalRequest {
                    target: "foo.rs".into(),
                    content: "+line".into(),
                    action: ApprovalAction::ReplaceFile,
                    timeout_secs: 60,
                    argv: None,
                },
            },
        };
        st.apply_turn_event("turn-1", ev1.clone());
        st.apply_turn_event("turn-1", ev1); // duplicate ignored
        st.apply_turn_event("turn-1", ev2);
        assert_eq!(
            st.feed,
            vec![FeedRow::Assistant {
                text: "Hello ".into(),
                media_paths: Vec::new(),
            }]
        );
        assert_eq!(st.pending_approval.as_ref().unwrap().approval_id, 7);

        st.apply_turn_event(
            "turn-1",
            SequencedTurnEvent {
                seq: 3,
                event: TurnStreamEvent::ApprovalResolved { approval_id: 7 },
            },
        );
        assert!(st.pending_approval.is_none());

        st.apply_turn_event(
            "turn-1",
            SequencedTurnEvent {
                seq: 4,
                event: TurnStreamEvent::Done {
                    exit_code: 0,
                    cancelled: false,
                },
            },
        );
        assert!(!st.streaming);
        assert!(st.active_turn_id.is_none());
    }

    #[test]
    fn clarify_approval_parses_questions_and_builds_submitted_json() {
        let mut st = GuiState::new(PathBuf::from("/tmp/p1"));
        st.active_turn_id = Some("turn-9".into());
        let payload = json!([
            {
                "qid": "q0",
                "question": "Pick targets",
                "choices": ["Linux (Recommended)", "Windows"],
                "multi_select": true
            },
            {
                "qid": "q1",
                "question": "Release tag?",
                "choices": null,
                "multi_select": false
            }
        ])
        .to_string();

        st.apply_turn_event(
            "turn-9",
            SequencedTurnEvent {
                seq: 1,
                event: TurnStreamEvent::ApprovalRequired {
                    approval_id: 3,
                    request: ApprovalRequest {
                        target: "clarify".into(),
                        content: payload,
                        action: ApprovalAction::Clarify,
                        timeout_secs: 90,
                        argv: None,
                    },
                },
            },
        );
        assert!(st.pending_approval.is_none());
        let clarify = st.pending_clarify.as_mut().expect("clarify parsed");
        clarify.toggle_choice("q0", "Linux (Recommended)", true);
        clarify.toggle_choice("q0", "Windows", true);
        clarify.active_index = 1;
        clarify
            .active_buffer_mut()
            .unwrap()
            .insert_str("gui-v0.1.0");

        let ApprovalDecision::Answered(raw) = clarify.build_submitted_decision() else {
            panic!("expected Answered decision");
        };
        let parsed: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["outcome"], "submitted");
        assert_eq!(
            parsed["answers"]["q0"],
            json!(["Linux (Recommended)", "Windows"])
        );
        assert_eq!(parsed["answers"]["q1"], json!("gui-v0.1.0"));
    }

    #[test]
    fn tool_lifecycle_and_profile_reset_maintain_isolation() {
        let mut st = GuiState::new(PathBuf::from("/tmp/profile-a"));
        st.active_turn_id = Some("turn-2".into());
        st.streaming = true;

        st.apply_turn_event(
            "turn-2",
            SequencedTurnEvent {
                seq: 1,
                event: TurnStreamEvent::ToolStarted {
                    name: "read_file".into(),
                    detail: Some("Cargo.toml".into()),
                },
            },
        );
        st.apply_turn_event(
            "turn-2",
            SequencedTurnEvent {
                seq: 2,
                event: TurnStreamEvent::ToolFinished {
                    name: "read_file".into(),
                    succeeded: true,
                    summary: Some("ok".into()),
                },
            },
        );
        assert_eq!(
            st.feed,
            vec![FeedRow::Tool {
                name: "read_file".into(),
                detail: Some("Cargo.toml".into()),
                summary: Some("ok".into()),
                live_output: Vec::new(),
                media_paths: Vec::new(),
                state: ToolCardState::Succeeded,
            }]
        );

        st.reset_for_profile(PathBuf::from("/tmp/profile-b"));
        assert_eq!(st.active_profile, PathBuf::from("/tmp/profile-b"));
        assert!(st.sessions.is_empty());
        assert!(st.feed.is_empty());
        assert!(st.selected_session_id.is_none());
        assert!(st.active_turn_id.is_none());
        assert_eq!(st.last_seq, 0);
        assert!(!st.streaming);
        assert!(st.pending_approval.is_none());
        assert!(st.pending_clarify.is_none());
    }

    #[test]
    fn load_transcript_reattaches_active_turn_and_note_active_turns_resumes() {
        let mut st = GuiState::new(PathBuf::from("/tmp/profile-a"));
        let session = SessionSummary {
            id: "sess-42".into(),
            title: Some("Investigate".into()),
            model: Some("test-model".into()),
            cwd: None,
            started_at: 100.0,
            message_count: 2,
        };
        let items = vec![
            TranscriptItem {
                role: "user".into(),
                content: "Check status".into(),
                tool_name: None,
            },
            TranscriptItem {
                role: "assistant".into(),
                content: "   ".into(),
                tool_name: None,
            },
            TranscriptItem {
                role: "tool".into(),
                content: "exit 0".into(),
                tool_name: Some("terminal".into()),
            },
        ];
        st.load_transcript(session, items, Some("turn-live".into()));
        assert_eq!(st.selected_session_id.as_deref(), Some("sess-42"));
        assert_eq!(st.active_turn_id.as_deref(), Some("turn-live"));
        assert!(st.streaming);
        assert_eq!(st.feed.len(), 2);

        st.last_seq = 5;
        let sub = st.note_active_turns(&[ActiveTurnSummary {
            turn_id: "turn-live".into(),
            session_id: Some("sess-42".into()),
            query: "Check status".into(),
            latest_seq: 8,
            has_pending_approval: false,
            finished: false,
        }]);
        assert_eq!(sub, Some(("turn-live".into(), 5)));
    }

    #[test]
    fn computes_and_inserts_at_and_skill_completions() {
        let dir = std::env::temp_dir().join(format!("hsr-gui-comp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let work = dir.join("work");
        let profile = dir.join("profile");
        std::fs::create_dir_all(work.join("src")).unwrap();
        std::fs::write(work.join("src/lib.rs"), "pub fn x() {}").unwrap();
        std::fs::create_dir_all(profile.join("skills/dev/audit")).unwrap();
        std::fs::write(
            profile.join("skills/dev/audit/SKILL.md"),
            "---\nname: audit\ndescription: Run audit\n---\nBody",
        )
        .unwrap();

        let mut st = GuiState::new(profile);
        st.composer_input.insert_str("Review @lib");
        let (_, at_items) = st.compute_completions(&work).expect("at completions");
        let file_item = at_items
            .iter()
            .find(|i| i.replacement == "@file:src/lib.rs")
            .cloned()
            .expect("lib.rs completion");
        st.insert_completion(&file_item);
        assert_eq!(st.composer_input.as_str(), "Review @file:src/lib.rs ");

        let _ = hermes_runtime::context_refs::list_skill_commands(Some(&st.active_profile));
        st.composer_input.clear();
        st.composer_input.insert_str("/au");
        let (_, slash_items) = st.compute_completions(&work).expect("slash completions");
        assert!(slash_items.iter().any(|i| i.replacement == "/audit"));

        st.composer_input.clear();
        st.composer_input.insert_str("/bro");
        let (_, browser_items) = st.compute_completions(&work).expect("browser completions");
        let browser_item = browser_items
            .into_iter()
            .find(|i| i.replacement == "/browser")
            .expect("/browser completion");
        st.insert_completion(&browser_item);
        assert_eq!(st.composer_input.as_str(), "/browser ");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_transcript_marks_failed_tool_results_and_summarizes_cleanly() {
        let mut st = GuiState::new(PathBuf::from("/tmp/profile-a"));
        let session = SessionSummary {
            id: "sess-tools".into(),
            title: Some("Tool failures".into()),
            model: Some("test-model".into()),
            cwd: None,
            started_at: 200.0,
            message_count: 3,
        };
        let items = vec![
            TranscriptItem {
                role: "tool".into(),
                content: json!({
                    "error": "Code execution requires user approval, which is unavailable in this environment.",
                    "status": "approval_unavailable"
                })
                .to_string(),
                tool_name: Some("execute_code".into()),
            },
            TranscriptItem {
                role: "tool".into(),
                content: json!({
                    "output": "hello world",
                    "exit_code": 0
                })
                .to_string(),
                tool_name: Some("terminal".into()),
            },
            TranscriptItem {
                role: "tool".into(),
                content: json!({
                    "status": "ok",
                    "total_available": 3
                })
                .to_string(),
                tool_name: Some("search_tools".into()),
            },
        ];

        st.load_transcript(session, items, None);
        assert_eq!(
            st.feed,
            vec![
                FeedRow::Tool {
                    name: "execute_code".into(),
                    detail: None,
                    summary: Some(
                        "Code execution requires user approval, which is unavailable in this environment."
                            .into()
                    ),
                    live_output: Vec::new(),
                    media_paths: Vec::new(),
                    state: ToolCardState::Failed,
                },
                FeedRow::Tool {
                    name: "terminal".into(),
                    detail: None,
                    summary: Some("hello world".into()),
                    live_output: Vec::new(),
                    media_paths: Vec::new(),
                    state: ToolCardState::Succeeded,
                },
                FeedRow::Tool {
                    name: "search_tools".into(),
                    detail: None,
                    summary: Some("3 matching tool(s)".into()),
                    live_output: Vec::new(),
                    media_paths: Vec::new(),
                    state: ToolCardState::Succeeded,
                },
            ]
        );
    }

    #[test]
    fn handle_session_deleted_removes_entry_and_clears_active_view_if_selected() {
        let mut st = GuiState::new(PathBuf::from("/tmp/profile-a"));
        st.sessions = vec![
            SessionSummary {
                id: "sess-1".into(),
                title: Some("First".into()),
                model: None,
                cwd: None,
                started_at: 1.0,
                message_count: 2,
            },
            SessionSummary {
                id: "sess-2".into(),
                title: Some("Second".into()),
                model: None,
                cwd: None,
                started_at: 2.0,
                message_count: 4,
            },
        ];
        st.selected_session_id = Some("sess-1".into());
        st.feed.push(FeedRow::User("hello".into()));
        st.confirm_delete_session_id = Some("sess-2".into());

        // Deleting a non-selected session keeps the active conversation intact.
        st.handle_session_deleted("sess-2");
        assert_eq!(st.sessions.len(), 1);
        assert_eq!(st.sessions[0].id, "sess-1");
        assert_eq!(st.selected_session_id.as_deref(), Some("sess-1"));
        assert_eq!(st.feed.len(), 1);
        assert!(st.confirm_delete_session_id.is_none());

        // Deleting the currently selected session resets to a clean new chat.
        st.handle_session_deleted("sess-1");
        assert!(st.sessions.is_empty());
        assert!(st.selected_session_id.is_none());
        assert!(st.feed.is_empty());
    }

    #[test]
    fn ignores_leading_whitespace_only_text_delta_before_tool_cards() {
        let mut st = GuiState::new(PathBuf::from("/tmp/profile-a"));
        st.active_turn_id = Some("t-1".into());
        st.apply_turn_event(
            "t-1",
            SequencedTurnEvent {
                seq: 1,
                event: TurnStreamEvent::TextDelta {
                    text: "\n\n  ".into(),
                },
            },
        );
        assert!(st.feed.is_empty());
        st.apply_turn_event(
            "t-1",
            SequencedTurnEvent {
                seq: 2,
                event: TurnStreamEvent::ToolStarted {
                    name: "execute_code".into(),
                    detail: None,
                },
            },
        );
        assert_eq!(st.feed.len(), 1);
    }

    #[test]
    fn tool_media_events_and_persisted_media_lines_validate_roots_and_reject_unc() {
        let base = std::env::temp_dir().join(format!(
            "hermes-gui-media-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let profile = base.join("profile-a");
        let cache_images = profile.join("cache").join("images");
        let workspace = base.join("workspace");
        let outside = base.join("outside");
        std::fs::create_dir_all(&cache_images).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let cached_png = cache_images.join("img_abcdef012345.png");
        let ws_png = workspace.join("diagram.png");
        let outside_png = outside.join("secret.png");
        std::fs::write(&cached_png, b"png").unwrap();
        std::fs::write(&ws_png, b"png").unwrap();
        std::fs::write(&outside_png, b"png").unwrap();

        let canon_cached = std::fs::canonicalize(&cached_png).unwrap();
        let canon_ws = std::fs::canonicalize(&ws_png).unwrap();

        let mut st = GuiState::new(profile.clone());
        st.set_workspace_path_text(&workspace);
        st.active_turn_id = Some("t-media".into());
        st.apply_turn_event(
            "t-media",
            SequencedTurnEvent {
                seq: 1,
                event: TurnStreamEvent::ToolStarted {
                    name: "mcp__a3_ds__ds_preview".into(),
                    detail: None,
                },
            },
        );
        st.apply_turn_event(
            "t-media",
            SequencedTurnEvent {
                seq: 2,
                event: TurnStreamEvent::ToolMedia {
                    name: "mcp__a3_ds__ds_preview".into(),
                    path: cached_png.display().to_string(),
                },
            },
        );
        // UNC and outside paths must be rejected even on ToolMedia.
        st.apply_turn_event(
            "t-media",
            SequencedTurnEvent {
                seq: 3,
                event: TurnStreamEvent::ToolMedia {
                    name: "mcp__a3_ds__ds_preview".into(),
                    path: r"\\evil.example\share\x.png".into(),
                },
            },
        );
        st.apply_turn_event(
            "t-media",
            SequencedTurnEvent {
                seq: 4,
                event: TurnStreamEvent::ToolMedia {
                    name: "mcp__a3_ds__ds_preview".into(),
                    path: outside_png.display().to_string(),
                },
            },
        );
        st.apply_turn_event(
            "t-media",
            SequencedTurnEvent {
                seq: 5,
                event: TurnStreamEvent::ToolFinished {
                    name: "mcp__a3_ds__ds_preview".into(),
                    succeeded: true,
                    summary: None,
                },
            },
        );
        assert_eq!(
            st.feed,
            vec![FeedRow::Tool {
                name: "mcp__a3_ds__ds_preview".into(),
                detail: None,
                summary: None,
                live_output: Vec::new(),
                media_paths: vec![canon_cached.clone()],
                state: ToolCardState::Succeeded,
            }]
        );

        let text = format!(
            "Страница: /tmp/preview.html\n\
             MEDIA:{}\n\
             MEDIA:diagram.png\n\
             MEDIA:{}\n\
             MEDIA:\\\\evil.example\\share\\x.png\n\
             MEDIA://evil.example/share/y.png\n\
             MEDIA:/tmp/audio.ogg",
            cached_png.display(),
            outside_png.display()
        );
        let extracted = extract_media_image_paths(&text, &profile, Some(&workspace));
        assert_eq!(extracted, vec![canon_cached, canon_ws]);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn composer_history_cycles_up_down_preserves_draft_and_persists_per_profile() {
        let dir = std::env::temp_dir().join(format!(
            "hermes-gui-history-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let mut st = GuiState::new(dir.clone());
        assert!(!st.history_up(false));
        st.record_prompt("first question");
        st.record_prompt("/mcp list");

        // Typing a draft and pressing Up saves the draft and recalls previous prompts.
        st.composer_input.set_text("my draft");
        assert!(st.history_up(false));
        assert_eq!(st.composer_input.as_str(), "/mcp list");
        // Palette is dismissed while browsing history so a slash command doesn't hijack Up/Down.
        assert!(st.palette_dismissed);

        assert!(st.history_up(false));
        assert_eq!(st.composer_input.as_str(), "first question");

        // Pressing Down walks forward and restores the draft past the newest entry.
        assert!(st.history_down(false));
        assert_eq!(st.composer_input.as_str(), "/mcp list");
        assert!(st.history_down(false));
        assert_eq!(st.composer_input.as_str(), "my draft");
        assert_eq!(st.history_pos, None);

        // Multiline draft moves cursor up first before recalling history.
        st.composer_input.set_text("line1\nline2");
        assert!(st.history_up(false));
        assert_eq!(st.composer_input.as_str(), "line1\nline2");
        assert_eq!(st.history_pos, None);
        assert!(st.history_up(false));
        assert_eq!(st.composer_input.as_str(), "/mcp list");

        // New GuiState on the same profile loads the persisted `.hsr_history`.
        let mut reloaded = GuiState::new(dir.clone());
        assert!(reloaded.history_up(false));
        assert_eq!(reloaded.composer_input.as_str(), "/mcp list");
        assert!(reloaded.history_up(false));
        assert_eq!(reloaded.composer_input.as_str(), "first question");

        // Switching project workspace scopes prompt history per project directory.
        let proj_a = dir.join("proj-a");
        let proj_b = dir.join("proj-b");
        std::fs::create_dir_all(&proj_a).unwrap();
        std::fs::create_dir_all(&proj_b).unwrap();

        st.set_workspace_path_text(&proj_a);
        assert!(!st.history_up(false));
        st.record_prompt("alpha prompt");

        st.set_workspace_path_text(&proj_b);
        assert!(
            !st.history_up(false),
            "proj-b should not inherit proj-a prompt history"
        );
        st.record_prompt("beta prompt");

        st.set_workspace_path_text(&proj_a);
        assert!(st.history_up(false));
        assert_eq!(st.composer_input.as_str(), "alpha prompt");
        assert_eq!(st.prompt_history, vec!["alpha prompt"]);
        assert!(st.history_up(false));
        assert_eq!(st.composer_input.as_str(), "alpha prompt");

        st.set_workspace_path_text(&proj_b);
        assert!(st.history_up(false));
        assert_eq!(st.composer_input.as_str(), "beta prompt");
        assert_eq!(st.prompt_history, vec!["beta prompt"]);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
