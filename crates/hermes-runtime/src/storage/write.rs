#[cfg(unix)]
use crate::paths::PathExt;
use std::borrow::Cow;
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{
    params, Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior,
};
use serde_json::{json, Map, Value};

use super::{
    is_writable_schema_version, read_schema_version, resume::ResumeState, StorageError,
    UnfinishedTurn, CONTENT_JSON_PREFIX, MIN_MIGRATABLE_SCHEMA_VERSION, SCHEMA_VERSION,
};
use crate::reasoning_blocks::BLOCKS;
use crate::turn::{CompletedTurn, TurnHistory, REASONING};

pub(super) const SCHEMA: &str = include_str!("schema_v33.sql");
pub(super) const FTS_STORAGE_VERSION: &str = "3";
pub(super) const RANDOM_UID: &str = "SELECT lower(hex(randomblob(16)))";

pub struct SessionWriter<'a> {
    profile: &'a Path,
    started_at: f64,
    source: String,
    planned_id: Option<String>,
    resume: Option<ResumeState>,
    caller_history: bool,
    carry_history: bool,
    unfinished: Option<UnfinishedTurn>,
}

pub(super) fn generate_session_id(started_at: f64) -> String {
    use ring::rand::{SecureRandom, SystemRandom};
    use std::fmt::Write as _;

    let secs = started_at.trunc() as i64;
    let stamp = chrono::DateTime::<chrono::Utc>::from_timestamp(secs, 0)
        .unwrap_or_default()
        .format("%Y%m%d_%H%M%S");
    let mut bytes = [0u8; 8];
    let _ = SystemRandom::new().fill(&mut bytes);
    let mut hex = String::with_capacity(16);
    for b in bytes {
        let _ = write!(&mut hex, "{b:02x}");
    }
    format!("{stamp}_{hex}")
}

impl<'a> SessionWriter<'a> {
    pub fn prepare(profile: &'a Path) -> Result<Self, StorageError> {
        super::recover_unfinished_turns(profile);
        let path = profile.join("state.db");
        if database_exists(&path)? {
            retry_busy(|| {
                let connection = open_database(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
                verify_write_schema(&connection)
            })?;
        }
        let started_at = timestamp();
        Ok(Self {
            profile,
            started_at,
            source: "cli".to_owned(),
            planned_id: Some(generate_session_id(started_at)),
            resume: None,
            caller_history: false,
            carry_history: false,
            unfinished: None,
        })
    }

    /// A writer for the first turn of session `id`, whose own process did not live to save it.
    pub(super) fn recovered(profile: &'a Path, id: &str, started_at: f64, source: &str) -> Self {
        Self {
            profile,
            started_at,
            source: source.to_owned(),
            planned_id: Some(id.to_owned()),
            resume: None,
            caller_history: false,
            carry_history: true,
            unfinished: None,
        }
    }

    /// Keep the coming turn on disk while it runs; `history` is what it continues.
    pub fn track_turn(&mut self, history: &TurnHistory, cwd: &Path) {
        let mut header = json!({
            "id": self.session_id(),
            "source": self.source,
            "started_at": self.started_at,
            "cwd": cwd.to_string_lossy(),
        });
        if let Some(resume) = &self.resume {
            header["base"] = resume.base();
            header["lease"] = json!(resume.lease());
        } else if self.carry_history {
            header["carried"] = json!(history.messages());
        }
        self.unfinished = Some(UnfinishedTurn::new(self.profile, header));
    }

    pub fn unfinished(&self) -> Option<&UnfinishedTurn> {
        self.unfinished.as_ref()
    }

    /// The turn is not to be kept: sent again, it would be refused again.
    pub fn forget_turn(&mut self) {
        if let Some(turn) = self.unfinished.take() {
            turn.remove();
        }
    }

    /// Tag a newly created session with its origin (e.g. `"api_server"`, `"telegram"`,
    /// `"discord"`, `"slack"`, `"acp"`). Defaults to `"cli"`.
    pub fn with_source(mut self, source: impl Into<String>) -> Self {
        let src = source.into();
        if !src.trim().is_empty() {
            self.source = src;
        }
        self
    }

    /// Remove the last user message and every subsequent message (assistant/tool rows) of the
    /// last turn in `session_id`, keeping FTS5 indexes synchronized via triggers.
    ///
    /// Returns the number of deleted messages (`0` if the session has no active user message).
    pub fn undo_last_turn(profile: &Path, session_id: &str) -> Result<usize, StorageError> {
        let path = profile.join("state.db");
        if !database_exists(&path)? {
            return Err(StorageError::SessionNotFound(session_id.to_owned()));
        }
        let mut connection = open_write(&path)?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        verify_write_schema(&transaction)?;
        let exists: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE id = ?1)",
            [session_id],
            |row| row.get(0),
        )?;
        if !exists {
            return Err(StorageError::SessionNotFound(session_id.to_owned()));
        }
        let last_user_id: Option<i64> = transaction.query_row(
            "SELECT MAX(id) FROM messages WHERE session_id = ?1 AND role = 'user' AND active = 1",
            [session_id],
            |row| row.get(0),
        )?;
        let Some(cut_id) = last_user_id else {
            return Ok(0);
        };
        let deleted = transaction.execute(
            "DELETE FROM messages WHERE session_id = ?1 AND id >= ?2",
            params![session_id, cut_id],
        )?;
        transaction.execute(
            "UPDATE sessions
             SET message_count = (SELECT COUNT(*) FROM messages WHERE session_id = ?1 AND active = 1)
             WHERE id = ?1",
            [session_id],
        )?;
        transaction.commit()?;
        Ok(deleted)
    }

    /// Permanently delete `session_id` and its dependent rows (messages, FTS via triggers,
    /// admissions, worker records, locks/leases) from `<profile>/state.db`.
    pub fn delete_session(profile: &Path, session_id: &str) -> Result<bool, StorageError> {
        let path = profile.join("state.db");
        if !database_exists(&path)? {
            return Ok(false);
        }
        let mut connection = open_write(&path)?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        verify_write_schema(&transaction)?;
        let exists: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE id = ?1)",
            [session_id],
            |row| row.get(0),
        )?;
        if !exists {
            return Ok(false);
        }
        transaction.execute(
            "UPDATE sessions SET parent_session_id = NULL WHERE parent_session_id = ?1",
            [session_id],
        )?;
        transaction.execute(
            "DELETE FROM worker_receipts
             WHERE execution_id IN (SELECT execution_id FROM worker_executions WHERE session_id = ?1)",
            [session_id],
        )?;
        transaction.execute(
            "DELETE FROM worker_executions WHERE session_id = ?1",
            [session_id],
        )?;
        transaction.execute(
            "DELETE FROM session_admissions WHERE target_session_id = ?1",
            [session_id],
        )?;
        transaction.execute(
            "DELETE FROM compression_locks WHERE session_id = ?1",
            [session_id],
        )?;
        transaction.execute(
            "DELETE FROM session_turn_leases WHERE conversation_id = ?1",
            [session_id],
        )?;
        transaction.execute("DELETE FROM messages WHERE session_id = ?1", [session_id])?;
        let deleted = transaction.execute("DELETE FROM sessions WHERE id = ?1", [session_id])?;
        transaction.commit()?;
        Ok(deleted > 0)
    }

    pub fn prepare_resume(profile: &'a Path, id: &str) -> Result<Self, StorageError> {
        let mut writer = Self::prepare(profile)?;
        writer.planned_id = None;
        writer.resume = Some(ResumeState::acquire(&profile.join("state.db"), id)?);
        Ok(writer)
    }

    /// Ensure `<profile>/state.db` exists with the canonical v33 + FTS3 schema.
    ///
    /// Returns `Ok(true)` if a fresh database was initialized, or `Ok(false)` if an existing
    /// compatible database was already present (never overwrites existing data).
    pub fn ensure_initialized(profile: &Path) -> Result<bool, StorageError> {
        let path = profile.join("state.db");
        if database_exists(&path)? {
            let connection = open_database(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            verify_write_schema(&connection)?;
            return Ok(false);
        }
        fs::create_dir_all(profile)?;
        let temporary = tempfile::NamedTempFile::new_in(profile)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = temporary
                .as_file()
                .set_permissions(fs::Permissions::from_mode(0o600));
        }
        {
            let mut connection = open_write(temporary.path())?;
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            initialize_schema(&transaction)?;
            transaction.commit()?;
        }
        temporary.as_file().sync_all()?;
        match temporary.persist_noclobber(&path) {
            Ok(_) => {
                #[cfg(unix)]
                fs::File::open(profile)?.sync_all()?;
                if let Ok(conn) = open_write(&path) {
                    let _ = conn
                        .execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;");
                }
                Ok(true)
            }
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
            Err(error) => Err(error.error.into()),
        }
    }

    /// The session being resumed, or the unique session id pre-allocated for a new conversation
    /// so tools (Python kernel, terminal cwd, background processes) isolate state from turn 1 and
    /// keep the same key on subsequent resumed turns.
    pub fn session_id(&self) -> Option<&str> {
        self.resume
            .as_ref()
            .map(ResumeState::id)
            .or(self.planned_id.as_deref())
    }

    /// The turn continues a conversation its caller keeps, not the stored transcript: only the
    /// turn's own messages are saved, and a compaction of the caller's messages is not.
    pub fn use_caller_history(&mut self) {
        self.caller_history = true;
    }

    /// Save the replayed conversation along with the turn when this starts a new session.
    pub fn carry_history(&mut self) {
        self.carry_history = true;
    }

    /// The claim on the resumed session, to renew while a long turn runs.
    pub fn lease(&self) -> Option<SessionLease> {
        let (root, holder) = self.resume.as_ref()?.lease();
        Some(SessionLease {
            path: self.profile.join("state.db"),
            root,
            holder,
        })
    }

    pub fn saved_model(&self) -> Option<&str> {
        self.resume.as_ref().and_then(ResumeState::model)
    }

    pub fn take_history(&mut self) -> TurnHistory {
        self.resume
            .as_mut()
            .map_or_else(TurnHistory::default, ResumeState::take_history)
    }

    pub fn refresh(&self) -> Result<(), StorageError> {
        self.resume.as_ref().map_or(Ok(()), ResumeState::refresh)
    }

    /// Persist a manual compaction (`/compress`) on a resumed session without appending a new turn.
    pub fn save_compaction(&mut self, history: &TurnHistory) -> Result<usize, StorageError> {
        let ended_at = timestamp().max(self.started_at);
        let resume = self.resume.as_mut().ok_or(StorageError::InvalidTurn)?;
        resume.commit_compaction(history, ended_at)
    }

    /// Save the turn. Each attempt is one transaction, so a busy database is safe to retry.
    pub fn save(&mut self, turn: &CompletedTurn, cwd: &Path) -> Result<String, StorageError> {
        let id = retry_busy(|| self.save_once(turn, cwd))?;
        self.forget_turn();
        Ok(id)
    }

    fn save_once(&mut self, turn: &CompletedTurn, cwd: &Path) -> Result<String, StorageError> {
        let path = self.profile.join("state.db");
        let ended_at = timestamp().max(self.started_at);
        if let Some(resume) = self.resume.as_mut() {
            return resume.append(turn, self.started_at, ended_at, self.caller_history);
        }
        if !database_exists(&path)? {
            fs::create_dir_all(self.profile)?;
            // Initialize privately. Publishing the SQLite file without overwriting prevents
            // racing first turns from replacing each other's profile databases.
            let temporary = tempfile::NamedTempFile::new_in(self.profile)?;
            let id = self.write_turn(temporary.path(), turn, cwd, ended_at, true)?;
            temporary.as_file().sync_all()?;
            match temporary.persist_noclobber(&path) {
                Ok(_) => {
                    #[cfg(unix)]
                    fs::File::open(self.profile)?.sync_all()?;
                    // Enable WAL mode after atomic publication so concurrent readers/writers
                    // do not hit SQLITE_BUSY, while keeping the pre-publish temp file self-contained.
                    if let Ok(conn) = open_write(&path) {
                        let _ = conn.execute_batch(
                            "PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;",
                        );
                    }
                    return Ok(id);
                }
                Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.error.into()),
            }
        }
        self.write_turn(&path, turn, cwd, ended_at, false)
    }

    fn write_turn(
        &self,
        path: &Path,
        turn: &CompletedTurn,
        cwd: &Path,
        ended_at: f64,
        initialize: bool,
    ) -> Result<String, StorageError> {
        let mut connection = open_write(path)?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if initialize {
            initialize_schema(&transaction)?;
        } else {
            // Repeat the check under the write lock after the provider call.
            verify_write_schema(&transaction)?;
        }
        let id: String = match &self.planned_id {
            Some(id) => id.clone(),
            None => transaction.query_row(
                "SELECT strftime('%Y%m%d_%H%M%S', ?1, 'unixepoch', 'localtime') || '_' || lower(hex(randomblob(8)))",
                [self.started_at],
                |row| row.get(0),
            )?,
        };
        let profile_name = self
            .profile
            .parent()
            .filter(|parent| parent.ends_with("profiles"))
            .and_then(|_| self.profile.file_name()?.to_str())
            .unwrap_or("default");
        let normalized_cwd = crate::paths::normalize_project_dir(cwd);
        let cwd_str = normalized_cwd.to_str().or_else(|| cwd.to_str());
        transaction.execute(
            "INSERT INTO sessions(id, source, created_source, model, system_prompt, cwd, profile_name,
                                  started_at, ended_at, end_reason, last_activity_at)
             VALUES (?1, ?2, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'agent_close', ?8)",
            params![
                id,
                self.source,
                turn.model,
                turn.system_prompt,
                cwd_str,
                profile_name,
                self.started_at,
                ended_at
            ],
        )?;
        let carried: &[Value] = if self.carry_history {
            &turn.replayed_history
        } else {
            &[]
        };
        let tool_call_count =
            insert_messages(&transaction, &id, carried, self.started_at, ended_at)?
                + insert_messages(&transaction, &id, &turn.messages, self.started_at, ended_at)?;
        transaction.execute(
            "UPDATE sessions SET message_count = ?2, tool_call_count = ?3 WHERE id = ?1",
            params![
                id,
                (carried.len() + turn.messages.len()) as i64,
                tool_call_count as i64
            ],
        )?;
        add_usage(&transaction, &id, turn)?;
        transaction.commit()?;
        Ok(id)
    }
}

/// Add the tokens of `turn` to those of its session. As in the reference, `input_tokens` leaves out
/// the tokens read from the cache.
pub(super) fn add_usage(
    transaction: &Transaction<'_>,
    session_id: &str,
    turn: &CompletedTurn,
) -> Result<(), StorageError> {
    let count = |tokens: u64| i64::try_from(tokens).unwrap_or(i64::MAX);
    transaction.execute(
        "UPDATE sessions SET
             input_tokens = COALESCE(input_tokens, 0) + ?2,
             cache_read_tokens = COALESCE(cache_read_tokens, 0) + ?3,
             output_tokens = COALESCE(output_tokens, 0) + ?4,
             api_call_count = COALESCE(api_call_count, 0) + ?5
         WHERE id = ?1",
        params![
            session_id,
            count(turn.input_tokens.saturating_sub(turn.cached_tokens)),
            count(turn.cached_tokens),
            count(turn.output_tokens),
            count(turn.requests),
        ],
    )?;
    Ok(())
}

/// What the turns of a saved session have cost: new input tokens, cached input tokens, output
/// tokens and requests. Older versions did not count, so their turns are missing here.
pub fn session_usage(profile: &Path, id: &str) -> Result<Option<[u64; 4]>, StorageError> {
    let path = profile.join("state.db");
    if !database_exists(&path)? {
        return Ok(None);
    }
    let connection = open_database(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let found = connection
        .query_row(
            "SELECT input_tokens, cache_read_tokens, output_tokens, api_call_count
             FROM sessions WHERE id = ?1",
            [id],
            |row| {
                let count = |index: usize| -> rusqlite::Result<u64> {
                    let value: Option<i64> = row.get(index)?;
                    Ok(u64::try_from(value.unwrap_or(0)).unwrap_or(0))
                };
                Ok([count(0)?, count(1)?, count(2)?, count(3)?])
            },
        )
        .optional()?;
    Ok(found)
}

/// A claim on a session that can be renewed from another thread than its writer's.
#[derive(Clone)]
pub struct SessionLease {
    path: std::path::PathBuf,
    root: String,
    holder: String,
}

impl SessionLease {
    pub fn renew(&self) -> Result<(), StorageError> {
        retry_busy(|| {
            let connection = open_write(&self.path)?;
            super::resume::renew_lease(&connection, &self.root, &self.holder)
        })
    }
}

/// Run `attempt` again while the database is busy, for at most `BUSY_TIMEOUT`. SQLite reports some
/// conflicts at once, without waiting for `busy_timeout`: switching to WAL, recovering the log after
/// a crash, or the last connection closing while several runs of the gateway open the file.
pub(super) fn retry_busy<T>(
    mut attempt: impl FnMut() -> Result<T, StorageError>,
) -> Result<T, StorageError> {
    let started = std::time::Instant::now();
    loop {
        match attempt() {
            Err(StorageError::Database(error))
                if matches!(
                    error.sqlite_error_code(),
                    Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
                ) && started.elapsed() < super::BUSY_TIMEOUT =>
            {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            result => return result,
        }
    }
}

#[cfg(test)]
mod busy_tests {
    use super::*;

    fn busy() -> StorageError {
        StorageError::Database(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            None,
        ))
    }

    #[test]
    fn a_busy_database_is_retried_and_other_errors_are_not() {
        let mut calls = 0;
        let result = retry_busy(|| {
            calls += 1;
            if calls < 3 {
                Err(busy())
            } else {
                Ok(calls)
            }
        });
        assert!(matches!(result, Ok(3)));

        let mut calls = 0;
        let result: Result<(), _> = retry_busy(|| {
            calls += 1;
            Err(StorageError::InvalidTurn)
        });
        assert!(matches!(result, Err(StorageError::InvalidTurn)));
        assert_eq!(calls, 1);
    }
}

fn database_exists(path: &Path) -> Result<bool, StorageError> {
    match path.symlink_metadata() {
        Ok(metadata) if metadata.is_file() => Ok(true),
        Ok(_) => Err(StorageError::InvalidDatabaseFile),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn open_database(path: &Path, flags: OpenFlags) -> Result<Connection, StorageError> {
    // SQLite's Unix NOFOLLOW also rejects directory aliases such as macOS /var.
    // Resolve the directory and leave the database filename for SQLite to check.
    #[cfg(unix)]
    let resolved = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .canonical()?
        .join(path.file_name().ok_or(StorageError::InvalidDatabaseFile)?);
    #[cfg(unix)]
    let path = resolved.as_path();
    let connection = Connection::open_with_flags(path, flags | OpenFlags::SQLITE_OPEN_NOFOLLOW)?;
    connection.busy_timeout(super::BUSY_TIMEOUT)?;
    Ok(connection)
}

pub(super) fn session_exists(path: &Path, id: &str) -> Result<bool, StorageError> {
    retry_busy(|| {
        let connection = open_database(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let sql = "SELECT EXISTS(SELECT 1 FROM sessions WHERE id = ?1)";
        Ok(connection.query_row(sql, [id], |row| row.get(0))?)
    })
}

pub(super) fn open_write(path: &Path) -> Result<Connection, StorageError> {
    let connection = open_database(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    connection.pragma_update(None, "foreign_keys", true)?;
    Ok(connection)
}

pub(super) fn verify_write_schema(connection: &Connection) -> Result<(), StorageError> {
    match read_schema_version(connection)? {
        version if is_writable_schema_version(version) => {}
        version if (MIN_MIGRATABLE_SCHEMA_VERSION..SCHEMA_VERSION).contains(&version) => {
            return Err(StorageError::ReadOnlySchema(version));
        }
        version => return Err(StorageError::UnsupportedSchema(version)),
    }
    verify_fts_layout(connection)
}

pub(super) fn verify_fts_layout(connection: &Connection) -> Result<(), StorageError> {
    let ready = connection.query_row(
        "SELECT COALESCE((SELECT value = ?1 FROM state_meta WHERE key = 'fts_storage_version'), 0)
          AND NOT EXISTS (SELECT 1 FROM state_meta WHERE key IN ('fts_stale', 'fts_rebuild_high_water', 'fts_rebuild_progress'))
          AND EXISTS (SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'messages_fts'
                      AND instr(sql, 'messages_fts_src') > 0)
          AND EXISTS (SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'messages_fts_trigram'
                      AND instr(sql, 'messages_fts_trigram_src') > 0)
          AND (SELECT count(*) FROM sqlite_schema WHERE type = 'trigger' AND tbl_name = 'messages'
               AND name IN ('messages_fts_insert', 'messages_fts_update', 'messages_fts_delete',
                            'messages_fts_trigram_insert', 'messages_fts_trigram_update',
                            'messages_fts_trigram_delete')) = 6",
        [FTS_STORAGE_VERSION],
        |row| row.get::<_, bool>(0),
    )?;
    if !ready {
        return Err(StorageError::UnsupportedFtsLayout);
    }
    Ok(())
}

fn initialize_schema(connection: &Transaction<'_>) -> rusqlite::Result<()> {
    connection.execute_batch(SCHEMA)?;
    connection.execute(
        "INSERT INTO schema_version(version) VALUES (?1)",
        [SCHEMA_VERSION],
    )?;
    connection.execute(
        "INSERT INTO state_meta(key, value) VALUES
            ('fts_storage_version', ?1),
            ('store_instance_id', lower(hex(randomblob(16)))),
            ('store_created_at_utc', strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now')),
            ('message_uid_backfill', '1'),
            ('legacy_refusal_repair', '1')",
        [FTS_STORAGE_VERSION],
    )?;
    Ok(())
}

pub(super) fn insert_messages(
    transaction: &Transaction<'_>,
    id: &str,
    messages: &[Value],
    started_at: f64,
    ended_at: f64,
) -> Result<usize, StorageError> {
    let mut statement = transaction.prepare(
        "INSERT INTO messages(session_id, role, content, timestamp, tool_calls, tool_call_id,
                              tool_name, finish_reason, active, tool_call_uids, tool_call_uid,
                              reasoning_content, reasoning_details, codex_reasoning_items)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 1, ?9, ?10, ?11, ?12, ?13)",
    )?;
    let mut mint_uid = transaction.prepare(RANDOM_UID)?;
    let mut calls_by_id = HashMap::new();
    let mut tool_call_count = 0;
    let mut timestamp = started_at;
    for message in messages {
        let role = message["role"].as_str().ok_or(StorageError::InvalidTurn)?;
        let content = match &message["content"] {
            Value::Null => None,
            Value::String(text) if !text.starts_with(CONTENT_JSON_PREFIX) => {
                Some(Cow::Borrowed(text.as_str()))
            }
            value => Some(Cow::Owned(format!("{CONTENT_JSON_PREFIX}{value}"))),
        };
        let calls = message["tool_calls"].as_array();
        let mut uids = Map::new();
        if let Some(calls) = calls {
            tool_call_count += calls.len();
            for call in calls {
                let call_id = call["id"].as_str().ok_or(StorageError::InvalidTurn)?;
                let name = call["function"]["name"]
                    .as_str()
                    .ok_or(StorageError::InvalidTurn)?;
                if !uids.contains_key(call_id) {
                    let uid: String = mint_uid.query_row([], |row| row.get(0))?;
                    uids.insert(call_id.into(), Value::from(uid.clone()));
                    calls_by_id.insert(call_id, (name, uid));
                }
            }
        }
        let call_id = message["tool_call_id"].as_str();
        let tool = call_id.and_then(|id| calls_by_id.get(id));
        let finish_reason = (role == "assistant").then_some(if calls.is_some() {
            "tool_calls"
        } else {
            "stop"
        });
        // The reference has a column for each kind.
        let encrypted = message[BLOCKS][1]["type"] == "reasoning";
        let blocks = message.get(BLOCKS).map(Value::to_string);
        let call_uids = (!uids.is_empty()).then(|| Value::Object(uids).to_string());
        statement.execute(params![
            id,
            role,
            content.as_deref(),
            timestamp,
            calls.map(|_| message["tool_calls"].to_string()),
            call_id,
            tool.map(|(name, _)| name),
            finish_reason,
            call_uids,
            tool.map(|(_, uid)| uid),
            message[REASONING].as_str(),
            blocks.as_ref().filter(|_| !encrypted),
            blocks.as_ref().filter(|_| encrypted),
        ])?;
        timestamp = (timestamp + 1e-6).min(ended_at);
    }
    Ok(tool_call_count)
}

pub(super) fn timestamp() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |duration| duration.as_secs_f64())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_session_writers_preallocate_unique_ids_and_persist_them() {
        let dir = tempfile::tempdir().unwrap();
        let w1 = SessionWriter::prepare(dir.path()).unwrap();
        let w2 = SessionWriter::prepare(dir.path()).unwrap();
        let id1 = w1.session_id().expect("preallocated session id 1");
        let id2 = w2.session_id().expect("preallocated session id 2");
        assert!(!id1.is_empty());
        assert_ne!(id1, id2);
        assert_ne!(id1, "default");
        assert_ne!(id2, "default");
    }

    #[test]
    fn delete_session_removes_session_messages_and_fts_entries() {
        let dir = tempfile::tempdir().unwrap();
        let mut writer = SessionWriter::prepare(dir.path()).unwrap();
        let turn = CompletedTurn {
            model: "test-model".into(),
            final_response: "answer-beta".into(),
            system_prompt: "system".into(),
            replayed_history: Vec::new(),
            messages: vec![
                serde_json::json!({"role": "user", "content": "unique-delete-token-alpha"}),
                serde_json::json!({"role": "assistant", "content": "answer-beta"}),
            ],
            compaction: None,
            input_tokens: 0,
            output_tokens: 0,
            cached_tokens: 0,
            requests: 0,
            context_tokens: 0,
            context_estimated: false,
        };
        let id = writer.save(&turn, dir.path()).unwrap();

        assert!(SessionWriter::delete_session(dir.path(), &id).unwrap());
        assert!(!SessionWriter::delete_session(dir.path(), &id).unwrap());

        let store = super::super::SessionStore::open_read_only(dir.path()).unwrap();
        assert!(store.recent(10, None).unwrap().is_empty());
        assert!(store
            .recent(10, Some("unique-delete-token-alpha"))
            .unwrap()
            .is_empty());
    }

    #[test]
    fn a_lease_is_renewed_from_outside_its_writer_until_it_is_lost() {
        let dir = tempfile::tempdir().unwrap();
        let turn = CompletedTurn {
            model: "test-model".into(),
            final_response: "answer".into(),
            system_prompt: "system".into(),
            replayed_history: Vec::new(),
            messages: vec![
                serde_json::json!({"role": "user", "content": "question"}),
                serde_json::json!({"role": "assistant", "content": "answer"}),
            ],
            compaction: None,
            input_tokens: 0,
            output_tokens: 0,
            cached_tokens: 0,
            requests: 0,
            context_tokens: 0,
            context_estimated: false,
        };
        let id = SessionWriter::prepare(dir.path())
            .unwrap()
            .save(&turn, dir.path())
            .unwrap();
        let writer = SessionWriter::prepare_resume(dir.path(), &id).unwrap();
        let lease = writer.lease().unwrap();
        let db = open_write(&dir.path().join("state.db")).unwrap();
        let expire_in = |seconds: f64| {
            db.execute(
                "UPDATE session_turn_leases SET expires_at = ?1",
                [timestamp() + seconds],
            )
            .unwrap();
        };
        let left = || -> f64 {
            let at: f64 = db
                .query_row("SELECT expires_at FROM session_turn_leases", [], |row| {
                    row.get(0)
                })
                .unwrap();
            at - timestamp()
        };
        expire_in(20.0);
        lease.renew().unwrap();
        assert!(left() > 200.0);
        // Somebody else may have claimed the session since: an expired claim is not revived.
        expire_in(-1.0);
        assert!(matches!(
            lease.renew(),
            Err(StorageError::SessionChanged(_))
        ));
        assert!(left() < 0.0);
    }
}
