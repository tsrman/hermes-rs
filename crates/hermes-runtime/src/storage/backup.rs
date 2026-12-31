//! Copies of `state.db` in `<profile>/backups`, made about once a day before a turn.
//!
//! `sessions.backup_hours` (24; 0 turns them off) and `sessions.backup_keep` (7) in `config.yaml`
//! set how often a copy is made and how many stay.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::backup::{Backup, StepResult};
use rusqlite::Connection;

use super::{open_read_only, StorageError, BUSY_TIMEOUT};

const FOLDER: &str = "backups";
const DEFAULT_HOURS: f64 = 24.0;
const DEFAULT_KEEP: usize = 7;

/// Make a copy if the last one is old enough. A text for the person when that failed.
pub fn backup_sessions_if_due(profile: &Path) -> Option<String> {
    let (hours, keep) = settings(profile);
    if hours <= 0.0 || !profile.join("state.db").is_file() {
        return None;
    }
    let is_due = || {
        let newest = copies(profile).pop()?;
        let age = fs::metadata(newest).ok()?.modified().ok()?.elapsed().ok()?;
        Some(age.as_secs_f64() >= hours * 3600.0)
    };
    if !is_due().unwrap_or(true) {
        return None;
    }
    let made = (|| {
        fs::create_dir_all(profile.join(FOLDER))?;
        let lock = File::create(profile.join(FOLDER).join(".lock"))?;
        // Another process makes the copy, or has just made it.
        if lock.try_lock().is_err() || !is_due().unwrap_or(true) {
            return Ok(());
        }
        backup_sessions(profile, None)?;
        prune(profile, keep);
        Ok::<_, StorageError>(())
    })();
    let error = made.err()?;
    Some(format!("Could not back up state.db: {error}"))
}

/// Copy `state.db` as it is now, also while it is in use, to `output` or into the backup folder.
/// The copy is checked before it gets its name.
pub fn backup_sessions(profile: &Path, output: Option<&Path>) -> Result<PathBuf, StorageError> {
    let target = match output {
        Some(path) => path.to_owned(),
        None => {
            let now = chrono::DateTime::<chrono::Utc>::from(std::time::SystemTime::now())
                .format("%Y%m%d-%H%M%S");
            profile.join(FOLDER).join(format!("state-{now}.db"))
        }
    };
    let folder = target
        .parent()
        .filter(|folder| !folder.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    if output.is_none() {
        fs::create_dir_all(folder)?;
    }
    let source = open_read_only(profile)?;
    let temporary = tempfile::NamedTempFile::new_in(folder)?;
    let mut copy = Connection::open(temporary.path())?;
    {
        let backup = Backup::new(&source, &mut copy)?;
        let started = std::time::Instant::now();
        loop {
            match backup.step(-1)? {
                StepResult::Done => break,
                _ if started.elapsed() < BUSY_TIMEOUT => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                _ => return Err(StorageError::SessionBusy("state.db".into())),
            }
        }
    }
    // One file without `-wal` and `-shm` beside it.
    copy.pragma_update_and_check(None, "journal_mode", "DELETE", |_| Ok(()))?;
    let state: String = copy.query_row("PRAGMA quick_check(1)", [], |row| row.get(0))?;
    if state != "ok" {
        return Err(StorageError::DamagedDatabase(state));
    }
    drop(copy);
    temporary.as_file().sync_all()?;
    temporary
        .persist_noclobber(&target)
        .map_err(|error| error.error)?;
    Ok(target)
}

fn settings(profile: &Path) -> (f64, usize) {
    let config: serde_yaml::Value = fs::read_to_string(profile.join("config.yaml"))
        .ok()
        .and_then(|text| serde_yaml::from_str(&text).ok())
        .unwrap_or_default();
    let hours = config["sessions"]["backup_hours"].as_f64();
    let keep = config["sessions"]["backup_keep"].as_u64();
    (
        hours.unwrap_or(DEFAULT_HOURS),
        keep.map_or(DEFAULT_KEEP, |keep| keep.max(1) as usize),
    )
}

/// The automatic copies, the oldest first.
fn copies(profile: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = fs::read_dir(profile.join(FOLDER))
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| is_copy(path))
        .collect();
    found.sort();
    found
}

/// Only files with exactly the name given above are counted, and removed later.
fn is_copy(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix("state-")?.strip_suffix(".db"))
        .is_some_and(|time| {
            time.len() == 15
                && time.bytes().enumerate().all(|(at, byte)| match at {
                    8 => byte == b'-',
                    _ => byte.is_ascii_digit(),
                })
        })
}

fn prune(profile: &Path, keep: usize) {
    let copies = copies(profile);
    for old in &copies[..copies.len().saturating_sub(keep)] {
        let _ = fs::remove_file(old);
    }
}

#[cfg(test)]
mod tests {
    use super::super::SessionWriter;
    use super::*;

    #[test]
    fn a_copy_is_made_once_a_day_and_old_ones_go() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        assert_eq!(backup_sessions_if_due(home), None);
        assert!(!home.join(FOLDER).exists(), "nothing to copy yet");
        SessionWriter::ensure_initialized(home).unwrap();
        assert_eq!(backup_sessions_if_due(home), None);
        let first = copies(home);
        assert_eq!(first.len(), 1);
        let copy = Connection::open(&first[0]).unwrap();
        let sessions: i64 = copy
            .query_row("SELECT count(*) FROM sessions", [], |row| row.get(0))
            .unwrap();
        assert_eq!(sessions, 0);
        drop(copy);
        backup_sessions_if_due(home);
        assert_eq!(copies(home), first, "the copy is fresh");

        let own = home.join(FOLDER).join("state-mine.db");
        fs::write(&own, "x").unwrap();
        for day in 1..=9 {
            let old = home
                .join(FOLDER)
                .join(format!("state-2020010{day}-000000.db"));
            fs::write(old, "x").unwrap();
        }
        let long_ago = std::time::SystemTime::now() - Duration::from_secs(25 * 3600);
        let file = File::options().write(true).open(&first[0]).unwrap();
        file.set_modified(long_ago).unwrap();
        drop(file); // Windows renames only a closed file
                    // The same second would give the same name.
        fs::rename(
            &first[0],
            home.join(FOLDER).join("state-20200110-000000.db"),
        )
        .unwrap();
        assert_eq!(backup_sessions_if_due(home), None);
        assert_eq!(copies(home).len(), DEFAULT_KEEP);
        assert!(own.exists());
    }

    #[test]
    fn copies_can_be_turned_off_and_a_damaged_database_replaces_no_copy() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        SessionWriter::ensure_initialized(home).unwrap();
        fs::write(home.join("config.yaml"), "sessions: {backup_hours: 0}").unwrap();
        assert_eq!(backup_sessions_if_due(home), None);
        assert!(copies(home).is_empty());
        fs::write(home.join("config.yaml"), "sessions: {backup_hours: 1}").unwrap();
        fs::write(home.join("state.db"), "this is not a database at all").unwrap();
        let warning = backup_sessions_if_due(home).unwrap();
        assert!(
            warning.starts_with("Could not back up state.db"),
            "{warning}"
        );
        assert!(copies(home).is_empty());
    }
}
