//! Asynchronous bridge between the GPUI frontend and the profile's `hsr owner` daemon.
//!
//! Automatically spawns `hsr owner` for the chosen profile if none is running yet, exposes
//! non-blocking RPC helpers, and streams `SubscribeTurn` events with automatic reconnect and
//! `after_seq` replay recovery if the local socket drops.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use hermes_runtime::local_owner::{
    self, read_frame, send_v2_command, send_v2_command_with_timeout, write_frame,
    ActiveTurnSummary, ApprovalScope, GuiCommand, GuiReply, ProfileEntry, SequencedTurnEvent,
    SessionSummary, TranscriptItem, TurnStreamEvent, V2Envelope, PROTOCOL_V2,
};
use hermes_runtime::turn::ApprovalDecision;
use tokio::runtime::Runtime;

#[derive(Debug)]
pub enum BackendUpdate {
    Connected {
        profile: PathBuf,
        profiles: Vec<ProfileEntry>,
        view_revision: u64,
        active_turns: Vec<ActiveTurnSummary>,
    },
    Reconnecting {
        profile: PathBuf,
        message: String,
    },
    OwnerRestarted {
        profile: PathBuf,
    },
    SessionsLoaded(Vec<SessionSummary>),
    SessionDeleted {
        session_id: String,
    },
    TranscriptLoaded {
        session: SessionSummary,
        messages: Vec<TranscriptItem>,
        active_turn_id: Option<String>,
    },
    TurnStarted {
        turn_id: String,
    },
    TurnEvent {
        turn_id: String,
        event: SequencedTurnEvent,
    },
    SkillsSynced {
        profile: PathBuf,
        count: usize,
        message: String,
        is_error: bool,
    },
    OAuthProgress {
        profile: PathBuf,
        message: String,
    },
    OAuthFinished {
        profile: PathBuf,
        message: String,
        is_error: bool,
    },
    BrowserResult {
        profile: PathBuf,
        is_error: bool,
        message: String,
        connected: bool,
    },
    McpResult {
        profile: PathBuf,
        is_error: bool,
        message: String,
    },
    ConversationError(String),
    Error(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Request {
    Profile,
    Connect(u64),
    Search(u64),
    Conversation(u64),
    Subscription(u64, u64),
}

pub struct ScopedUpdate {
    profile_revision: u64,
    request: Request,
    update: BackendUpdate,
}

#[derive(Clone)]
struct UpdateSender {
    tx: Sender<ScopedUpdate>,
    profile_revision: u64,
    request: Request,
}

impl UpdateSender {
    fn send(&self, update: BackendUpdate) -> Result<(), ()> {
        self.tx
            .send(ScopedUpdate {
                profile_revision: self.profile_revision,
                request: self.request,
                update,
            })
            .map_err(|_| ())
    }
}

#[derive(Default)]
struct Revisions {
    profile: u64,
    view: u64,
    search: u64,
    connect: u64,
    subscription: u64,
}

impl Revisions {
    fn accepts(&self, profile: u64, request: Request) -> bool {
        profile == self.profile
            && match request {
                Request::Profile => true,
                Request::Connect(id) => self.connect == id,
                Request::Search(id) => self.search == id,
                Request::Conversation(id) => self.view == id,
                Request::Subscription(view, id) => self.view == view && self.subscription == id,
            }
    }
}

pub struct OwnerClient {
    rt: Option<Runtime>,
    tx: Sender<ScopedUpdate>,
    revisions: Revisions,
    stream: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for OwnerClient {
    fn drop(&mut self) {
        if let Some(stream) = self.stream.take() {
            stream.abort();
        }
        if let Some(rt) = self.rt.take() {
            rt.shutdown_background();
        }
    }
}

impl OwnerClient {
    pub fn new() -> Result<(Self, Receiver<ScopedUpdate>), String> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(|e| format!("Failed creating Tokio runtime: {e}"))?;
        let (tx, rx) = mpsc::channel();
        Ok((
            Self {
                rt: Some(rt),
                tx,
                revisions: Revisions::default(),
                stream: None,
            },
            rx,
        ))
    }

    fn runtime(&self) -> &Runtime {
        self.rt.as_ref().expect("OwnerClient runtime active")
    }

    fn sender(&self, request: Request) -> UpdateSender {
        UpdateSender {
            tx: self.tx.clone(),
            profile_revision: self.revisions.profile,
            request,
        }
    }

    pub fn current_update(&self, reply: ScopedUpdate) -> Option<BackendUpdate> {
        self.revisions
            .accepts(reply.profile_revision, reply.request)
            .then_some(reply.update)
    }

    pub fn view_revision(&self) -> u64 {
        self.revisions.view
    }

    pub fn change_view(&mut self) {
        self.revisions.view += 1;
        if let Some(stream) = self.stream.take() {
            stream.abort();
        }
    }

    pub fn change_profile(&mut self) {
        self.revisions.profile += 1;
        self.change_view();
    }

    pub fn connect_and_sync(&mut self, profile: PathBuf) {
        self.revisions.connect += 1;
        let tx = self.sender(Request::Connect(self.revisions.connect));
        let view_revision = self.revisions.view;
        self.runtime().spawn(async move {
            if let Err(err) = ensure_owner_running(&profile).await {
                let _ = tx.send(BackendUpdate::Error(err));
                return;
            }
            let profiles = match send_v2_command(&profile, GuiCommand::ListProfiles).await {
                Ok(GuiReply::Profiles { profiles }) => profiles,
                _ => local_owner::discover_profiles(&profile),
            };
            let active_turns = match send_v2_command(&profile, GuiCommand::ActiveTurns).await {
                Ok(GuiReply::ActiveTurns { turns }) => turns,
                _ => Vec::new(),
            };
            let _ = tx.send(BackendUpdate::Connected {
                profile,
                profiles,
                view_revision,
                active_turns,
            });
        });
    }

    pub fn list_sessions(&mut self, profile: PathBuf, query: String, cwd: Option<PathBuf>) {
        self.revisions.search += 1;
        let tx = self.sender(Request::Search(self.revisions.search));
        self.runtime().spawn(async move {
            let cmd = GuiCommand::ListSessions {
                limit: 50,
                query: (!query.trim().is_empty()).then_some(query),
                cwd: cwd.map(|p| p.display().to_string()),
            };
            match send_v2_command(&profile, cmd).await {
                Ok(GuiReply::Sessions { sessions }) => {
                    let _ = tx.send(BackendUpdate::SessionsLoaded(sessions));
                }
                Ok(GuiReply::Error { message }) => {
                    let _ = tx.send(BackendUpdate::Error(message));
                }
                Err(err) => {
                    let _ = tx.send(BackendUpdate::Error(err));
                }
                _ => {}
            }
        });
    }

    pub fn load_session(&mut self, profile: PathBuf, session_id: String) {
        self.change_view();
        let tx = self.sender(Request::Conversation(self.revisions.view));
        self.runtime().spawn(async move {
            match send_v2_command(&profile, GuiCommand::LoadSession { session_id }).await {
                Ok(GuiReply::Transcript {
                    session,
                    messages,
                    active_turn_id,
                }) => {
                    let _ = tx.send(BackendUpdate::TranscriptLoaded {
                        session,
                        messages,
                        active_turn_id,
                    });
                }
                Ok(GuiReply::Error { message }) => {
                    let _ = tx.send(BackendUpdate::ConversationError(message));
                }
                Err(err) => {
                    let _ = tx.send(BackendUpdate::ConversationError(err));
                }
                _ => {}
            }
        });
    }

    pub fn delete_session(&mut self, profile: PathBuf, session_id: String) {
        let tx = self.sender(Request::Profile);
        self.runtime().spawn(async move {
            match send_v2_command(
                &profile,
                GuiCommand::DeleteSession {
                    session_id: session_id.clone(),
                },
            )
            .await
            {
                Ok(GuiReply::Ack) => {
                    let _ = tx.send(BackendUpdate::SessionDeleted { session_id });
                }
                Ok(GuiReply::Error { message }) => {
                    let _ = tx.send(BackendUpdate::Error(message));
                }
                Err(err) => {
                    let _ = tx.send(BackendUpdate::Error(err));
                }
                _ => {}
            }
        });
    }

    pub fn start_turn(
        &mut self,
        profile: PathBuf,
        session_id: Option<String>,
        query: String,
        cwd: PathBuf,
        yolo: bool,
    ) {
        self.change_view();
        let tx = self.sender(Request::Conversation(self.revisions.view));
        let cwd_str = Some(cwd.display().to_string());
        self.runtime().spawn(async move {
            if let Err(err) = ensure_owner_running(&profile).await {
                let _ = tx.send(BackendUpdate::ConversationError(err));
                return;
            }
            let cmd = GuiCommand::StartTurn {
                session_id,
                query,
                model: None,
                cwd: cwd_str,
                yolo,
            };
            match send_v2_command(&profile, cmd).await {
                Ok(GuiReply::TurnStarted { turn_id }) => {
                    let _ = tx.send(BackendUpdate::TurnStarted { turn_id });
                }
                Ok(GuiReply::Error { message }) => {
                    let _ = tx.send(BackendUpdate::ConversationError(message));
                }
                Err(err) => {
                    let _ = tx.send(BackendUpdate::ConversationError(err));
                }
                _ => {}
            }
        });
    }

    pub fn subscribe_turn(&mut self, profile: PathBuf, turn_id: String, after_seq: u64) {
        if let Some(stream) = self.stream.take() {
            stream.abort();
        }
        self.revisions.subscription += 1;
        let tx = self.sender(Request::Subscription(
            self.revisions.view,
            self.revisions.subscription,
        ));
        self.stream = Some(
            self.runtime()
                .spawn(stream_turn_events(profile, turn_id, after_seq, tx)),
        );
    }

    pub fn cancel_turn(&self, profile: PathBuf, turn_id: String) {
        let tx = self.sender(Request::Conversation(self.revisions.view));
        self.runtime().spawn(async move {
            if let Err(err) = send_v2_command(&profile, GuiCommand::CancelTurn { turn_id }).await {
                let _ = tx.send(BackendUpdate::Error(err));
            }
        });
    }

    pub fn set_yolo(&self, profile: PathBuf, turn_id: String, enabled: bool) {
        let tx = self.sender(Request::Conversation(self.revisions.view));
        self.runtime().spawn(async move {
            if let Err(err) =
                send_v2_command(&profile, GuiCommand::SetYolo { turn_id, enabled }).await
            {
                let _ = tx.send(BackendUpdate::Error(err));
            }
        });
    }

    pub fn respond_approval(
        &self,
        profile: PathBuf,
        turn_id: String,
        approval_id: u64,
        decision: ApprovalDecision,
        scope: ApprovalScope,
    ) {
        let tx = self.sender(Request::Conversation(self.revisions.view));
        self.runtime().spawn(async move {
            let cmd = GuiCommand::RespondApproval {
                turn_id,
                approval_id,
                decision,
                scope,
            };
            match send_v2_command(&profile, cmd).await {
                Ok(GuiReply::Error { message }) => {
                    let _ = tx.send(BackendUpdate::Error(message));
                }
                Err(err) => {
                    let _ = tx.send(BackendUpdate::Error(err));
                }
                _ => {}
            }
        });
    }

    pub fn browser_command(&self, profile: PathBuf, argument: String) {
        let tx = self.sender(Request::Profile);
        self.runtime().spawn(async move {
            if let Err(err) = ensure_owner_running(&profile).await {
                let _ = tx.send(BackendUpdate::BrowserResult {
                    profile,
                    is_error: true,
                    message: err,
                    connected: false,
                });
                return;
            }
            match send_v2_command_with_timeout(
                &profile,
                GuiCommand::Browser { argument },
                Duration::from_secs(30),
            )
            .await
            {
                Ok(GuiReply::BrowserResult {
                    is_error,
                    message,
                    connected,
                }) => {
                    let _ = tx.send(BackendUpdate::BrowserResult {
                        profile,
                        is_error,
                        message,
                        connected,
                    });
                }
                Ok(GuiReply::Error { message }) => {
                    let _ = tx.send(BackendUpdate::BrowserResult {
                        profile,
                        is_error: true,
                        message,
                        connected: false,
                    });
                }
                Err(err) => {
                    let _ = tx.send(BackendUpdate::BrowserResult {
                        profile,
                        is_error: true,
                        message: err,
                        connected: false,
                    });
                }
                _ => {}
            }
        });
    }

    pub fn mcp_command(&self, profile: PathBuf, argument: String) {
        let tx = self.sender(Request::Profile);
        self.runtime().spawn(async move {
            if let Err(err) = ensure_owner_running(&profile).await {
                let _ = tx.send(BackendUpdate::McpResult {
                    profile,
                    is_error: true,
                    message: err,
                });
                return;
            }
            match send_v2_command_with_timeout(
                &profile,
                GuiCommand::Mcp { argument },
                Duration::from_secs(30),
            )
            .await
            {
                Ok(GuiReply::McpResult { is_error, message }) => {
                    let _ = tx.send(BackendUpdate::McpResult {
                        profile,
                        is_error,
                        message,
                    });
                }
                Ok(GuiReply::Error { message }) => {
                    let _ = tx.send(BackendUpdate::McpResult {
                        profile,
                        is_error: true,
                        message,
                    });
                }
                Err(err) => {
                    let _ = tx.send(BackendUpdate::McpResult {
                        profile,
                        is_error: true,
                        message: err,
                    });
                }
                _ => {}
            }
        });
    }

    pub fn sync_bundled_skills(&self, profile: PathBuf) {
        self.run_skills_sync(
            profile,
            hermes_runtime::skills_sync::SkillsSyncOptions::default(),
            "Skills sync failed",
        );
    }

    pub fn import_skills_from_path(&self, profile: PathBuf, path: PathBuf) {
        let opts = if path.is_dir() {
            hermes_runtime::skills_sync::SkillsSyncOptions {
                from_dir: Some(path),
                offline: true,
                ..hermes_runtime::skills_sync::SkillsSyncOptions::default()
            }
        } else {
            hermes_runtime::skills_sync::SkillsSyncOptions {
                from_zip: Some(path),
                offline: true,
                ..hermes_runtime::skills_sync::SkillsSyncOptions::default()
            }
        };
        self.run_skills_sync(profile, opts, "Skills import failed");
    }

    fn run_skills_sync(
        &self,
        profile: PathBuf,
        opts: hermes_runtime::skills_sync::SkillsSyncOptions,
        err_prefix: &'static str,
    ) {
        let tx = self.sender(Request::Profile);
        self.runtime().spawn(async move {
            let _ = hermes_runtime::config::ensure_profile_scaffold(&profile);
            match hermes_runtime::skills_sync::sync_skills(&profile, opts).await {
                Ok(report) => {
                    let count = hermes_runtime::skills_sync::list_installed_skills(&profile).len();
                    let msg = if report.opted_out {
                        "Bundled skills opted out (.no-bundled-skills).".into()
                    } else {
                        format!(
                            "Skills synced ({}): {} installed, {} kept ({count} total).",
                            report.source,
                            report.installed.len(),
                            report.skipped_existing.len()
                        )
                    };
                    let _ = tx.send(BackendUpdate::SkillsSynced {
                        profile,
                        count,
                        message: msg,
                        is_error: false,
                    });
                }
                Err(err) => {
                    let count = hermes_runtime::skills_sync::list_installed_skills(&profile).len();
                    let _ = tx.send(BackendUpdate::SkillsSynced {
                        profile,
                        count,
                        message: format!("{err_prefix}: {err}"),
                        is_error: true,
                    });
                }
            }
        });
    }

    pub fn run_oauth_login(&self, profile: PathBuf, provider: String) {
        let tx = self.sender(Request::Profile);
        self.runtime().spawn(async move {
            let tx_cb = tx.clone();
            let prof_cb = profile.clone();
            let opts = hermes_runtime::providers::oauth_login::LoginOptions {
                provider: provider.clone(),
                device_code: false,
                no_browser: false,
                port: None,
                region: None,
                portal_url: None,
                timeout_secs: 300,
                token: None,
            };
            let res =
                hermes_runtime::providers::oauth_login::login(&profile, opts, move |prompt| {
                    let msg = match prompt {
                        hermes_runtime::providers::oauth_login::LoginPrompt::OpenUrl { url } => {
                            format!("Opened browser sign-in: {url}")
                        }
                        hermes_runtime::providers::oauth_login::LoginPrompt::DeviceCode {
                            verification_uri,
                            user_code,
                            ..
                        } => format!("Open {verification_uri} and enter code: {user_code}"),
                        hermes_runtime::providers::oauth_login::LoginPrompt::Info(info) => info,
                    };
                    let _ = tx_cb.send(BackendUpdate::OAuthProgress {
                        profile: prof_cb.clone(),
                        message: msg,
                    });
                })
                .await;
            match res {
                Ok(done) => {
                    let _ = tx.send(BackendUpdate::OAuthFinished {
                        profile,
                        message: format!("Authenticated '{}' in auth.json (0600).", done.provider),
                        is_error: false,
                    });
                }
                Err(err) => {
                    let _ = tx.send(BackendUpdate::OAuthFinished {
                        profile,
                        message: format!("OAuth sign-in failed: {err}"),
                        is_error: true,
                    });
                }
            }
        });
    }
}

async fn stream_turn_events(
    profile: PathBuf,
    turn_id: String,
    initial_after_seq: u64,
    tx: UpdateSender,
) {
    let mut last_seq = initial_after_seq;
    let backoff_ms = [200u64, 500, 1000, 1500];
    let mut attempt = 0usize;

    loop {
        let mut stream = match local_owner::connect(&profile).await {
            Ok(Some(s)) => s,
            Ok(None) | Err(_) => {
                if attempt >= backoff_ms.len() {
                    let _ = tx.send(BackendUpdate::ConversationError(
                        "Lost connection to local session owner.".into(),
                    ));
                    return;
                }
                let _ = tx.send(BackendUpdate::Reconnecting {
                    profile: profile.clone(),
                    message: format!(
                        "Owner disconnected; reconnecting ({}/{})...",
                        attempt + 1,
                        backoff_ms.len()
                    ),
                });
                tokio::time::sleep(Duration::from_millis(backoff_ms[attempt])).await;
                attempt += 1;
                let _ = ensure_owner_running(&profile).await;
                continue;
            }
        };

        let env = V2Envelope {
            version: PROTOCOL_V2,
            command: GuiCommand::SubscribeTurn {
                turn_id: turn_id.clone(),
                after_seq: last_seq,
            },
        };
        if write_frame(&mut stream, &env).await.is_err() {
            if attempt >= backoff_ms.len() {
                let _ = tx.send(BackendUpdate::ConversationError(
                    "Failed subscribing to local owner turn stream.".into(),
                ));
                return;
            }
            attempt += 1;
            tokio::time::sleep(Duration::from_millis(backoff_ms[attempt - 1])).await;
            continue;
        }

        let mut received_any = false;
        loop {
            match read_frame::<GuiReply>(&mut stream).await {
                Ok(GuiReply::TurnEvent(ev)) => {
                    received_any = true;
                    attempt = 0;
                    if ev.seq > last_seq {
                        last_seq = ev.seq;
                    }
                    let done = matches!(ev.event, TurnStreamEvent::Done { .. });
                    let _ = tx.send(BackendUpdate::TurnEvent {
                        turn_id: turn_id.clone(),
                        event: ev,
                    });
                    if done {
                        return;
                    }
                }
                Ok(GuiReply::Error { message }) => {
                    if message.contains("Unknown turn_id") {
                        // Owner restarted cleanly; tell the UI to re-sync sessions & transcript.
                        let _ = tx.send(BackendUpdate::OwnerRestarted {
                            profile: profile.clone(),
                        });
                    } else {
                        let _ = tx.send(BackendUpdate::ConversationError(message));
                    }
                    return;
                }
                Ok(_) => {}
                Err(_) => {
                    // Socket dropped mid-stream; retry outer loop with `after_seq = last_seq`.
                    if !received_any && attempt >= backoff_ms.len() {
                        let _ = tx.send(BackendUpdate::ConversationError(
                            "Local owner stream closed unexpectedly.".into(),
                        ));
                        return;
                    }
                    let delay = backoff_ms[attempt.min(backoff_ms.len() - 1)];
                    attempt = (attempt + 1).min(backoff_ms.len());
                    let _ = tx.send(BackendUpdate::Reconnecting {
                        profile: profile.clone(),
                        message: "Reconnecting to local owner stream...".into(),
                    });
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                    let _ = ensure_owner_running(&profile).await;
                    break;
                }
            }
        }
    }
}

fn find_owner_binary() -> PathBuf {
    if let Ok(explicit) = std::env::var("HSR_BIN") {
        let p = PathBuf::from(explicit);
        if p.is_file() {
            return p;
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        return exe;
    }
    PathBuf::from(if cfg!(windows) { "hsr.exe" } else { "hsr" })
}

static OWNER_STDINS: std::sync::OnceLock<std::sync::Mutex<Vec<std::process::ChildStdin>>> =
    std::sync::OnceLock::new();

async fn ensure_owner_running(profile: &Path) -> Result<(), String> {
    if matches!(
        send_v2_command(profile, GuiCommand::Ping).await,
        Ok(GuiReply::Pong { .. })
    ) {
        return Ok(());
    }
    let owner_bin = find_owner_binary();
    let mut cmd = Command::new(&owner_bin);
    cmd.arg("owner")
        .env("HSR_HOME", profile)
        .env("HSR_OWNER_EXIT_ON_STDIN_EOF", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd.spawn().map_err(|e| {
        format!(
            "Failed spawning local owner ({}): {e}.",
            owner_bin.display()
        )
    })?;
    if let Some(stdin) = child.stdin.take() {
        let store = OWNER_STDINS.get_or_init(|| std::sync::Mutex::new(Vec::new()));
        if let Ok(mut guard) = store.lock() {
            guard.push(stdin);
        }
    }

    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        if matches!(
            send_v2_command(profile, GuiCommand::Ping).await,
            Ok(GuiReply::Pong { .. })
        ) {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
    Err(format!(
        "Local session owner for {} did not start within 4s.",
        profile.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queued_start_stream_transcript_and_search_replies_obey_navigation() {
        let (mut client, rx) = OwnerClient::new().unwrap();
        let conversation = client.sender(Request::Conversation(client.view_revision()));
        let stream = client.sender(Request::Subscription(client.view_revision(), 0));
        let search = client.sender(Request::Search(0));
        conversation
            .send(BackendUpdate::TurnStarted {
                turn_id: "turn-1".into(),
            })
            .unwrap();
        stream
            .send(BackendUpdate::OwnerRestarted {
                profile: "/a".into(),
            })
            .unwrap();
        client.change_view();
        for _ in 0..2 {
            assert!(client.current_update(rx.recv().unwrap()).is_none());
        }
        conversation
            .send(BackendUpdate::ConversationError("late transcript".into()))
            .unwrap();
        assert!(client.current_update(rx.recv().unwrap()).is_none());
        client.revisions.search += 1;
        search.send(BackendUpdate::SessionsLoaded(vec![])).unwrap();
        assert!(client.current_update(rx.recv().unwrap()).is_none());

        let current = client.sender(Request::Conversation(client.view_revision()));
        current
            .send(BackendUpdate::TurnStarted {
                turn_id: "turn-1".into(),
            })
            .unwrap();
        assert!(matches!(
            client.current_update(rx.recv().unwrap()),
            Some(BackendUpdate::TurnStarted { .. })
        ));
        let profile = client.sender(Request::Profile);
        client.change_profile();
        client.change_profile();
        profile
            .send(BackendUpdate::Error("old profile".into()))
            .unwrap();
        assert!(client.current_update(rx.recv().unwrap()).is_none());
    }
}
