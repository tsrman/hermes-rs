//! The running turn on disk, so that a crash or a power cut does not cost its work.
//!
//! `state.db` takes a turn as a whole once it has ended. Until then its messages also go, one line
//! each, into `<profile>/unfinished/<random>.jsonl`, which is removed when the turn is saved. A file
//! that nobody holds locked belongs to a process that has died: the next one to open a session of
//! the profile adds the turn to `state.db`, marked as interrupted.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

use super::resume::ResumeState;
use super::write::{generate_session_id, open_write, retry_busy, timestamp, SessionWriter};
use super::StorageError;
use crate::turn::{interrupted_tool_result, CompletedTurn, INTERRUPTED_REPLY};

pub(super) const FOLDER: &str = "unfinished";

/// How long the end of a turn waits for a slow disk.
const CLOSE_WAIT: Duration = Duration::from_secs(5);

/// The file of one running turn. Without a disk to write to the turn goes on without it.
///
/// A thread of its own writes: on a busy disk a flush takes many seconds, and the turn must not
/// wait for it.
pub struct UnfinishedTurn {
    path: PathBuf,
    /// What is known before the turn starts; the model and the prompt are added by the turn.
    header: Value,
    writer: Mutex<Option<Writer>>,
}

struct Writer {
    jobs: Sender<Job>,
    /// How many messages of the turn have been handed over.
    written: usize,
    /// The turn is saved, so the rest need not reach the disk.
    discard: Arc<AtomicBool>,
    /// Closed when the thread has let the file go.
    done: Receiver<()>,
}

enum Job {
    /// Empty the file and write the header.
    Begin(String),
    Add(String),
    #[cfg(test)]
    Read(Sender<Vec<u8>>),
}

impl UnfinishedTurn {
    pub(super) fn new(profile: &Path, header: Value) -> Self {
        let name = format!("{}.jsonl", generate_session_id(timestamp()));
        Self {
            path: profile.join(FOLDER).join(name),
            header,
            writer: Mutex::new(None),
        }
    }

    /// Start the turn, or start it over: a retry after a refusal begins with the question again.
    pub(crate) fn begin(&self, model: &str, system_prompt: &str) {
        let mut header = self.header.clone();
        header["model"] = json!(model);
        header["system_prompt"] = json!(system_prompt);
        let mut slot = self.writer.lock().unwrap_or_else(|p| p.into_inner());
        if slot.is_none() {
            *slot = self.start_writer();
        }
        if let Some(writer) = slot.as_mut() {
            writer.written = 0;
            let _ = writer.jobs.send(Job::Begin(format!("{header}\n")));
        }
    }

    fn start_writer(&self) -> Option<Writer> {
        let (jobs, queue) = channel();
        let (finished, done) = channel::<()>();
        let discard = Arc::new(AtomicBool::new(false));
        let (path, skip) = (self.path.clone(), Arc::clone(&discard));
        std::thread::Builder::new()
            .name("unfinished-turn".into())
            .spawn(move || {
                write_jobs(&path, &queue, &skip);
                drop(finished);
            })
            .ok()?;
        Some(Writer {
            jobs,
            written: 0,
            discard,
            done,
        })
    }

    /// Write down what is new in `messages`, the messages of the turn so far.
    pub(crate) fn record(&self, messages: &[Value]) {
        let mut slot = self.writer.lock().unwrap_or_else(|p| p.into_inner());
        let Some(writer) = slot.as_mut() else {
            return;
        };
        let new = messages.get(writer.written..).unwrap_or_default();
        if new.is_empty() {
            return;
        }
        writer.written = messages.len();
        let lines = new.iter().map(|message| format!("{message}\n")).collect();
        let _ = writer.jobs.send(Job::Add(lines));
    }

    /// The turn is in `state.db`, or not worth keeping.
    pub(super) fn remove(&self) {
        self.close(true);
    }

    /// Let the thread finish and free the file, which the next one to open the session looks at.
    fn close(&self, discard: bool) {
        let writer = self.writer.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(writer) = writer {
            writer.discard.store(discard, Ordering::SeqCst);
            drop(writer.jobs);
            let _ = writer.done.recv_timeout(CLOSE_WAIT);
        }
    }
}

impl Drop for UnfinishedTurn {
    fn drop(&mut self) {
        self.close(false);
    }
}

fn create(path: &Path) -> std::io::Result<File> {
    let folder = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(folder)?;
    let mut options = OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    // Until the lock is taken the file is empty, and an empty file is not recovered.
    file.try_lock().map_err(std::io::Error::from)?;
    Ok(file)
}

fn write_jobs(path: &Path, queue: &Receiver<Job>, discard: &AtomicBool) {
    let mut file = create(path).ok();
    #[cfg(unix)]
    let mut folder_synced = false;
    // After an error, such as a full disk, what is there stays and a cut last line is ignored
    // later. The file stays open and locked: its turn is still running.
    let mut broken = false;
    while let Ok(first) = queue.recv() {
        let Some(file) = file.as_mut() else {
            continue;
        };
        for job in std::iter::once(first).chain(queue.try_iter()) {
            if discard.load(Ordering::SeqCst) {
                continue;
            }
            match job {
                Job::Begin(header) => {
                    let emptied = file.set_len(0).and_then(|()| file.rewind());
                    broken = emptied
                        .and_then(|()| file.write_all(header.as_bytes()))
                        .is_err();
                }
                Job::Add(lines) => broken = broken || file.write_all(lines.as_bytes()).is_err(),
                #[cfg(test)]
                Job::Read(reply) => {
                    let mut data = Vec::new();
                    file.rewind().unwrap();
                    file.read_to_end(&mut data).unwrap();
                    reply.send(data).unwrap();
                }
            }
        }
        // Written lines outlive the process; only these flushes make them outlive the computer.
        if !broken && !discard.load(Ordering::SeqCst) {
            let _ = file.sync_data();
            #[cfg(unix)]
            if !folder_synced {
                let _ = path.parent().map(|folder| File::open(folder)?.sync_all());
                folder_synced = true;
            }
        }
    }
    if discard.load(Ordering::SeqCst) && file.is_some() {
        let _ = fs::remove_file(path);
    }
}

/// Add the turns that died with their process to their sessions. Gives the ids of these sessions.
pub fn recover_unfinished_turns(profile: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(profile.join(FOLDER)) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|kind| kind == "jsonl"))
        .collect();
    // Their names start with the time, and an earlier turn comes first.
    paths.sort();
    let mut recovered = Vec::new();
    for path in paths {
        let Ok(mut file) = OpenOptions::new().read(true).write(true).open(&path) else {
            continue;
        };
        if file.try_lock().is_err() {
            continue; // its turn is running
        }
        let mut data = Vec::new();
        if file.read_to_end(&mut data).is_err() {
            continue;
        }
        if data.is_empty() && is_recent(&file) {
            continue; // just being created
        }
        match recover(profile, &data) {
            Ok(id) => {
                let _ = fs::remove_file(&path);
                recovered.extend(id);
            }
            // The session is in use or the database cannot be written now: the next time then.
            Err(_) => continue,
        }
    }
    recovered
}

fn is_recent(file: &File) -> bool {
    let age = file.metadata().and_then(|data| data.modified());
    age.is_ok_and(|time| time.elapsed().is_ok_and(|age| age.as_secs() < 60))
}

/// `None` when there is nothing to add: no question, or the session has gone on or is deleted.
fn recover(profile: &Path, data: &[u8]) -> Result<Option<String>, StorageError> {
    let mut lines = data
        .split(|byte| *byte == b'\n')
        .map_while(|line| serde_json::from_slice::<Value>(line).ok());
    let Some(header) = lines.next() else {
        return Ok(None);
    };
    let mut messages: Vec<Value> = lines.collect();
    let (Some(id), Some(started_at)) = (header["id"].as_str(), header["started_at"].as_f64())
    else {
        return Ok(None);
    };
    if messages.is_empty() {
        return Ok(None);
    }
    close(&mut messages);
    let text = |name: &str| header[name].as_str().unwrap_or_default().to_owned();
    let mut turn = CompletedTurn {
        model: text("model"),
        final_response: String::new(),
        system_prompt: text("system_prompt"),
        replayed_history: header["carried"].as_array().cloned().unwrap_or_default(),
        messages,
        compaction: None,
        input_tokens: 0,
        output_tokens: 0,
        cached_tokens: 0,
        requests: 0,
        context_tokens: 0,
        context_estimated: true,
    };
    let path = profile.join("state.db");
    if header["base"].is_null() {
        if path.try_exists()? && super::write::session_exists(&path, id)? {
            return Ok(None); // it was saved after all
        }
        let mut writer = SessionWriter::recovered(profile, id, started_at, &text("source"));
        writer.save(&turn, Path::new(&text("cwd")))?;
        return Ok(Some(id.to_owned()));
    }
    // The dead process still has its claim on the session.
    retry_busy(|| {
        let claim = &header["lease"];
        open_write(&path)?.execute(
            "DELETE FROM session_turn_leases WHERE conversation_id = ?1 AND holder = ?2",
            [claim[0].as_str(), claim[1].as_str()],
        )?;
        Ok(())
    })?;
    let mut session = match ResumeState::acquire(&path, id) {
        Ok(session) => session,
        Err(StorageError::SessionNotFound(_)) => return Ok(None),
        Err(error) => return Err(error),
    };
    if session.id() != id || session.base() != header["base"] {
        return Ok(None);
    }
    turn.replayed_history = session.take_history().messages().to_vec();
    let saved = session.append(&turn, started_at, timestamp().max(started_at), false)?;
    Ok(Some(saved))
}

/// Give every tool call a result and the turn an answer, so that the conversation can go on.
fn close(messages: &mut Vec<Value>) {
    if let Some(at) = messages.iter().rposition(|m| m["tool_calls"].is_array()) {
        let answered: Vec<Value> = messages[at + 1..]
            .iter()
            .map(|message| message["tool_call_id"].clone())
            .collect();
        let calls = messages[at]["tool_calls"].as_array().cloned();
        let mut open = calls
            .unwrap_or_default()
            .into_iter()
            .filter(|call| !answered.contains(&call["id"]));
        // They run one after another: the first one without a result had been started.
        let mut started = true;
        for call in open.by_ref() {
            let name = call["function"]["name"].as_str().unwrap_or("tool");
            let content = interrupted_tool_result(name, started);
            started = false;
            messages.push(json!({"role": "tool", "tool_call_id": call["id"], "content": content}));
        }
    }
    let ended = messages
        .last()
        .is_some_and(|last| last["role"] == "assistant");
    if !ended {
        messages.push(json!({"role": "assistant", "content": INTERRUPTED_REPLY}));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn question(text: &str) -> Value {
        json!({"role": "user", "content": text})
    }

    fn call(ids: &[&str]) -> Value {
        let calls: Vec<Value> = ids
            .iter()
            .map(|id| {
                json!({"id": id, "type": "function",
                "function": {"name": "write_file", "arguments": "{}"}})
            })
            .collect();
        json!({"role": "assistant", "content": null, "tool_calls": calls})
    }

    fn result(id: &str) -> Value {
        json!({"role": "tool", "tool_call_id": id, "content": "done"})
    }

    fn history(profile: &Path, id: &str) -> Vec<String> {
        let mut writer = SessionWriter::prepare_resume(profile, id).unwrap();
        let history = writer.take_history();
        let text = |m: &Value| format!("{}: {}", m["role"], m["content"]);
        history.messages().iter().map(text).collect()
    }

    impl UnfinishedTurn {
        /// Through its own handle: on Windows nobody else can read a locked file.
        fn contents(&self) -> Vec<u8> {
            let (reply, data) = channel();
            let slot = self.writer.lock().unwrap();
            slot.as_ref().unwrap().jobs.send(Job::Read(reply)).unwrap();
            data.recv().unwrap()
        }
    }

    fn files(profile: &Path) -> usize {
        fs::read_dir(profile.join(FOLDER)).map_or(0, Iterator::count)
    }

    #[test]
    fn a_dead_first_turn_becomes_a_session_with_all_its_steps() {
        let dir = tempfile::tempdir().unwrap();
        let mut writer = SessionWriter::prepare(dir.path()).unwrap();
        let id = writer.session_id().unwrap().to_owned();
        writer.track_turn(&Default::default(), dir.path());
        let turn = writer.unfinished().unwrap();
        turn.begin("m", "prompt");
        let mut messages = vec![question("translate"), call(&["a", "b", "c"])];
        turn.record(&messages);
        messages.push(result("a"));
        turn.record(&messages);
        assert!(recover_unfinished_turns(dir.path()).is_empty(), "it runs");
        drop(writer);

        assert_eq!(recover_unfinished_turns(dir.path()), [id.as_str()]);
        assert_eq!(files(dir.path()), 0);
        let rows = history(dir.path(), &id);
        assert_eq!(rows.len(), 6, "{rows:?}");
        assert!(rows[0].contains("translate") && rows[2].contains("done"));
        assert!(rows[3].contains("write_file was abandoned"), "{rows:?}");
        assert!(rows[4].contains("write_file was skipped"), "{rows:?}");
        assert!(rows[5].contains("was interrupted"), "{rows:?}");
        assert!(recover_unfinished_turns(dir.path()).is_empty());
    }

    #[test]
    fn a_dead_later_turn_is_added_once_although_its_claim_is_fresh() {
        let dir = tempfile::tempdir().unwrap();
        let mut writer = SessionWriter::prepare(dir.path()).unwrap();
        let id = writer.session_id().unwrap().to_owned();
        writer.track_turn(&Default::default(), dir.path());
        writer.unfinished().unwrap().begin("m", "prompt");
        writer.unfinished().unwrap().record(&[question("one")]);
        drop(writer);
        // Opening the session is enough to have the turn back.
        let mut writer = SessionWriter::prepare_resume(dir.path(), &id).unwrap();
        let before = writer.take_history();
        assert_eq!(before.messages().len(), 2);
        writer.track_turn(&before, dir.path());
        writer.unfinished().unwrap().begin("m", "prompt");
        writer.unfinished().unwrap().record(&[question("two")]);
        // The answer comes from the writing thread, so the file is there afterwards.
        let copy = writer.unfinished().unwrap().contents();
        let file = fs::read_dir(dir.path().join(FOLDER)).unwrap().next();
        let file = file.unwrap().unwrap().path();
        std::mem::forget(writer); // a killed process does not give its claim back
        fs::remove_file(&file).unwrap();
        // The cut line of a crash in the middle of a write is left out.
        let cut = [&copy[..], b"{\"role\": \"assi"].concat();
        fs::write(file.with_file_name("copy.jsonl"), &cut).unwrap();

        assert_eq!(recover_unfinished_turns(dir.path()), [id.as_str()]);
        assert_eq!(history(dir.path(), &id).len(), 4);
        // The same file once more: the session has moved on, so nothing is added twice.
        fs::write(file.with_file_name("copy.jsonl"), &cut).unwrap();
        assert!(recover_unfinished_turns(dir.path()).is_empty());
        assert_eq!(history(dir.path(), &id).len(), 4);
        assert_eq!(files(dir.path()), 0);
    }

    #[test]
    fn a_turn_that_starts_over_forgets_its_first_attempt_and_a_dropped_one_leaves_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut writer = SessionWriter::prepare(dir.path()).unwrap();
        let id = writer.session_id().unwrap().to_owned();
        writer.track_turn(&Default::default(), dir.path());
        for text in ["first attempt, which is longer", "second"] {
            writer.unfinished().unwrap().begin("m", "prompt");
            writer.unfinished().unwrap().record(&[question(text)]);
        }
        drop(writer);
        recover_unfinished_turns(dir.path());
        let rows = history(dir.path(), &id);
        assert_eq!(rows.len(), 2);
        assert!(rows[0].contains("second"));

        let mut writer = SessionWriter::prepare(dir.path()).unwrap();
        writer.track_turn(&Default::default(), dir.path());
        writer.unfinished().unwrap().begin("m", "prompt");
        writer.unfinished().unwrap().record(&[question("refused")]);
        writer.forget_turn();
        drop(writer);
        assert_eq!(files(dir.path()), 0);
    }
}
