use hermes_runtime::turn::{ApprovalDecision, ApprovalRequest};

pub fn available() -> bool {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::io::IsTerminal;
        std::io::stdin().is_terminal() && terminal::open().is_ok()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        false
    }
}

use hermes_runtime::approval_policy::{self, ApprovalSettings, Verdict};

/// Set the rules that decide before the person is asked. The first call wins.
pub fn install(settings: ApprovalSettings) {
    approval_policy::install(settings);
}

/// How far an approval reaches.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Grant {
    Once,
    /// The rest of this conversation.
    Session,
    /// For a command: also saved to `command_allowlist`.
    Always,
}

pub fn precheck_with_policy(
    request: &ApprovalRequest,
    policy: &approval_policy::ApprovalPolicy,
) -> Option<ApprovalDecision> {
    match policy.decide(request) {
        Verdict::Allow => Some(ApprovalDecision::Approved),
        Verdict::Deny => Some(ApprovalDecision::Denied),
        Verdict::Ask => None,
    }
}

/// Evaluate the installed approval policy before prompting a person.
/// Returns `Some(decision)` when policy decides automatically, or `None` when a person must decide.
pub fn precheck_policy(request: &ApprovalRequest) -> Option<ApprovalDecision> {
    precheck_with_policy(request, approval_policy::installed()?)
}

/// Persist a session/always approval grant in the installed policy, returning any save error.
pub fn record_grant(request: &ApprovalRequest, grant: Grant) -> Option<String> {
    let policy = approval_policy::installed()?;
    match grant {
        Grant::Once => None,
        Grant::Session => {
            policy.remember_session(request);
            None
        }
        Grant::Always => policy.remember_always(request).1,
    }
}

/// Explain why a command was flagged by the installed approval policy, if applicable.
pub fn explain_flagged(request: &ApprovalRequest) -> Option<String> {
    approval_policy::installed()?.explain(request)
}

/// Parse a `clarify` answer line (choice index/indices or custom text). `None` = skipped.
pub fn parse_clarify_answer(
    line: &str,
    choices: &[String],
    multi: bool,
) -> Option<serde_json::Value> {
    parse_answer_impl(line, choices, multi)
}

/// Sanitize control characters before displaying untrusted tool text in a terminal.
pub fn sanitize_terminal_text(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_control() && c != '\n' && c != '\t' {
                '\u{fffd}'
            } else {
                c
            }
        })
        .collect()
}

pub async fn prompt(request: ApprovalRequest) -> ApprovalDecision {
    if let Some(decision) = precheck_policy(&request) {
        return decision;
    }
    let (decision, grant) = ask_person(&request).await;
    if matches!(decision, ApprovalDecision::Approved) {
        if let Some(error) = record_grant(&request, grant) {
            eprintln!("Could not save command_allowlist: {error}");
        }
    }
    decision
}

/// The person's answer, and how far it reaches.
async fn ask_person(request: &ApprovalRequest) -> (ApprovalDecision, Grant) {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::io::IsTerminal;
        use std::time::Duration;

        use hermes_runtime::turn::ApprovalAction;

        if !std::io::stdin().is_terminal() {
            return (ApprovalDecision::Unavailable, Grant::Once);
        }

        if matches!(request.action, ApprovalAction::Clarify) {
            // A limit of 0 waits for as long as the person takes.
            let asking = terminal::ask_questions(request);
            let outcome = if request.timeout_secs == 0 {
                Ok(asking.await)
            } else {
                tokio::time::timeout(Duration::from_secs(u64::from(request.timeout_secs)), asking)
                    .await
            };
            return (
                match outcome {
                    Ok(Ok(decision)) => decision,
                    Ok(Err(_)) => ApprovalDecision::Unavailable,
                    Err(_) => ApprovalDecision::TimedOut,
                },
                Grant::Once,
            );
        }
        match tokio::time::timeout(
            Duration::from_secs(u64::from(request.timeout_secs)),
            terminal::ask(request),
        )
        .await
        {
            Ok(Ok(answer)) => answer,
            Ok(Err(_)) => (ApprovalDecision::Unavailable, Grant::Once),
            Err(_) => (ApprovalDecision::TimedOut, Grant::Once),
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = request;
        (ApprovalDecision::Unavailable, Grant::Once)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod terminal {
    use std::fs::{File, OpenOptions};
    use std::io::{self, Read, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;

    use tokio::io::unix::AsyncFd;

    use hermes_runtime::turn::ApprovalAction;

    use super::{ApprovalDecision, ApprovalRequest, Grant};

    pub(super) fn open() -> io::Result<File> {
        #[cfg(target_os = "linux")]
        let device = "/dev/tty";
        #[cfg(target_os = "macos")]
        let device = stdin_device()?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_NOFOLLOW)
            .open(device)?;
        // SAFETY: these calls read the process group associated with a live
        // terminal descriptor and the group ID for this process.
        if unsafe { libc::tcgetpgrp(file.as_raw_fd()) } != unsafe { libc::getpgrp() } {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "terminal is not in foreground",
            ));
        }
        Ok(file)
    }

    #[cfg(target_os = "macos")]
    fn stdin_device() -> io::Result<std::path::PathBuf> {
        use std::ffi::{CStr, OsStr};
        use std::os::unix::ffi::OsStrExt;

        // Darwin rejects kqueue registration on /dev/tty, but supports it on
        // the underlying terminal device. Open it separately for O_NONBLOCK.
        let mut name = [0; libc::PATH_MAX as usize];
        // SAFETY: the live stdin descriptor is borrowed and the buffer is
        // writable for the supplied length.
        let error = unsafe {
            libc::ttyname_r(
                io::stdin().as_raw_fd(),
                name.as_mut_ptr().cast(),
                name.len(),
            )
        };
        if error != 0 {
            return Err(io::Error::from_raw_os_error(error));
        }
        let path = CStr::from_bytes_until_nul(&name)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        Ok(OsStr::from_bytes(path.to_bytes()).into())
    }

    pub(super) async fn ask(request: &ApprovalRequest) -> io::Result<(ApprovalDecision, Grant)> {
        let tty = open()?;
        // SAFETY: tcflush clears pending terminal input on a live descriptor.
        if unsafe { libc::tcflush(tty.as_raw_fd(), libc::TCIFLUSH) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `tty` is an owned `std::fs::File` whose fd remains valid for the `AsyncFd` lifetime.
        let tty = unsafe { AsyncFd::register(tty) }?;
        let (action, preview) = match request.action {
            ApprovalAction::CreateFile => ("Create file", "New file content"),
            ApprovalAction::ReplaceFile => ("Replace file", "New file content"),
            ApprovalAction::RunCommand => ("Run command in", "Command"),
            ApprovalAction::RunCode => ("Run Python code in", "Code"),
            ApprovalAction::ManageSkills => ("Change skills in", "Changes"),
            ApprovalAction::McpCall => ("Run MCP tool", "Arguments"),
            ApprovalAction::Clarify => return Err(io::Error::from(io::ErrorKind::InvalidInput)),
        };
        // A command is shown whole; a large file is shown in part, since the person approves
        // the place and the change, not a megabyte of text.
        let shown = if matches!(request.action, ApprovalAction::RunCommand)
            || request.content.chars().count() <= 6000
        {
            format!("{:?}", request.content)
        } else {
            let head: String = request.content.chars().take(6000).collect();
            format!(
                "{:?} … ({} more characters)",
                head,
                request.content.chars().count() - 6000
            )
        };
        let command = matches!(request.action, ApprovalAction::RunCommand);
        let reason = if command {
            super::approval_policy::installed()
                .and_then(|policy| policy.explain(request))
                .map(|why| format!("Flagged: {}\n", super::printable(&why)))
                .unwrap_or_default()
        } else {
            String::new()
        };
        let choices = if matches!(request.action, ApprovalAction::RunCode) {
            "Answer y to approve once, s for this session, a to always allow Python code (saved to config.yaml), anything else to deny.\nApprove? [y/s/a/N] "
        } else if matches!(request.action, ApprovalAction::ManageSkills) {
            "Answer y to approve once, s for this session, a to always allow skill changes (saved to config.yaml), anything else to deny.\nApprove? [y/s/a/N] "
        } else if matches!(request.action, ApprovalAction::McpCall) {
            "Answer y to approve once, s/a to allow this MCP tool for this session, anything else to deny.\nApprove? [y/s/a/N] "
        } else if command {
            "Answer y to approve once, s for this conversation, a to always allow what it was flagged for (saved to command_allowlist), anything else to deny.\nApprove? [y/s/a/N] "
        } else {
            "Answer y to approve once, s for this session, a to always allow file changes (saved to config.yaml), anything else to deny.\nApprove? [y/s/a/N] "
        };
        let prompt = format!(
            "\n{action} {:?}\n{preview} (escaped)\n{shown}\n{reason}{choices}",
            request.target
        );
        let mut remaining = prompt.as_bytes();
        while !remaining.is_empty() {
            let mut ready = tty.writable().await?;
            match ready.try_io(|fd| fd.get_ref().write(remaining)) {
                Ok(Ok(0)) => return Err(io::Error::from(io::ErrorKind::WriteZero)),
                Ok(Ok(written)) => remaining = &remaining[written..],
                Ok(Err(error)) => return Err(error),
                Err(_) => {}
            }
        }

        let mut answer = Vec::new();
        let mut bytes = [0; 128];
        loop {
            let mut ready = tty.readable().await?;
            match ready.try_io(|fd| fd.get_ref().read(&mut bytes)) {
                Ok(Ok(0)) => return Ok((ApprovalDecision::Denied, Grant::Once)),
                Ok(Ok(count)) => {
                    let received = &bytes[..count];
                    if let Some(end) = received.iter().position(|&byte| byte == b'\n') {
                        answer.extend_from_slice(&received[..end]);
                        let text = std::str::from_utf8(&answer)
                            .unwrap_or("")
                            .trim()
                            .to_lowercase();
                        let grant = match text.as_str() {
                            "a" | "always" => Some(Grant::Always),
                            "s" | "session" => Some(Grant::Session),
                            "y" | "yes" => Some(Grant::Once),
                            _ => None,
                        };
                        return Ok(match grant {
                            Some(grant) => (ApprovalDecision::Approved, grant),
                            None => (ApprovalDecision::Denied, Grant::Once),
                        });
                    }
                    answer.extend_from_slice(received);
                    if answer.len() >= bytes.len() {
                        return Ok((ApprovalDecision::Denied, Grant::Once));
                    }
                }
                Ok(Err(error)) => return Err(error),
                Err(_) => {}
            }
        }
    }

    async fn write_all(tty: &AsyncFd<File>, text: &str) -> io::Result<()> {
        let mut remaining = text.as_bytes();
        while !remaining.is_empty() {
            let mut ready = tty.writable().await?;
            match ready.try_io(|fd| fd.get_ref().write(remaining)) {
                Ok(Ok(0)) => return Err(io::Error::from(io::ErrorKind::WriteZero)),
                Ok(Ok(written)) => remaining = &remaining[written..],
                Ok(Err(error)) => return Err(error),
                Err(_) => {}
            }
        }
        Ok(())
    }

    /// The next line typed at the terminal, or `None` at end of input.
    async fn read_line(tty: &AsyncFd<File>, pending: &mut Vec<u8>) -> io::Result<Option<String>> {
        const MAX_LINE: usize = 8192;
        let mut bytes = [0; 512];
        loop {
            if let Some(end) = pending.iter().position(|&byte| byte == b'\n') {
                let line: Vec<u8> = pending.drain(..=end).collect();
                return Ok(Some(
                    String::from_utf8_lossy(&line[..end])
                        .trim_end_matches('\r')
                        .to_owned(),
                ));
            }
            if pending.len() >= MAX_LINE {
                return Ok(Some(String::from_utf8_lossy(pending).into_owned()));
            }
            let mut ready = tty.readable().await?;
            match ready.try_io(|fd| fd.get_ref().read(&mut bytes)) {
                Ok(Ok(0)) => return Ok(None),
                Ok(Ok(count)) => pending.extend_from_slice(&bytes[..count]),
                Ok(Err(error)) => return Err(error),
                Err(_) => {}
            }
        }
    }

    /// Put the questions of a `clarify` call to the person and collect the answers.
    pub(super) async fn ask_questions(request: &ApprovalRequest) -> io::Result<ApprovalDecision> {
        use serde_json::{json, Map, Value};

        let questions: Vec<Value> = serde_json::from_str(&request.content)
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?;
        let tty = open()?;
        // SAFETY: tcflush clears pending terminal input on a live descriptor.
        if unsafe { libc::tcflush(tty.as_raw_fd(), libc::TCIFLUSH) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `tty` is an owned `std::fs::File` whose fd remains valid for the `AsyncFd` lifetime.
        let tty = unsafe { AsyncFd::register(tty) }?;
        let mut pending = Vec::new();
        let mut answers = Map::new();
        for question in &questions {
            let choices: Vec<String> = question["choices"]
                .as_array()
                .map(|list| {
                    list.iter()
                        .filter_map(|c| c.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let multi = question["multi_select"].as_bool() == Some(true);
            let mut screen = format!(
                "\n{}\n",
                super::printable(question["question"].as_str().unwrap_or(""))
            );
            for (index, choice) in choices.iter().enumerate() {
                screen.push_str(&format!("  {}) {}\n", index + 1, super::printable(choice)));
            }
            screen.push_str(&match (choices.is_empty(), multi) {
                (true, _) => "Your answer (Enter to skip): ".to_owned(),
                (false, false) => "Number, or type your own answer (Enter to skip): ".to_owned(),
                (false, true) => {
                    "Numbers separated by commas, or type your own answer (Enter to skip): "
                        .to_owned()
                }
            });
            write_all(&tty, &screen).await?;
            let Some(line) = read_line(&tty, &mut pending).await? else {
                return Ok(ApprovalDecision::Denied);
            };
            let qid = question["qid"].as_str().unwrap_or_default().to_owned();
            answers.insert(
                qid,
                super::parse_answer(&line, &choices, multi).unwrap_or(Value::Null),
            );
        }
        let reply = json!({"answers": answers, "outcome": "submitted"});
        Ok(ApprovalDecision::Answered(reply.to_string()))
    }
}

/// Text for the terminal with control characters (escape sequences included) made harmless.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn printable(text: &str) -> String {
    sanitize_terminal_text(text)
}

/// An answer line as the value for the question: a choice by number, or the typed text.
/// `None` is a skipped question.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn parse_answer(line: &str, choices: &[String], multi: bool) -> Option<serde_json::Value> {
    parse_answer_impl(line, choices, multi)
}

fn parse_answer_impl(line: &str, choices: &[String], multi: bool) -> Option<serde_json::Value> {
    use serde_json::Value;

    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    let pick = |token: &str| -> Option<String> {
        let number: usize = token.trim().parse().ok()?;
        choices.get(number.checked_sub(1)?).cloned()
    };
    if multi {
        let tokens: Vec<&str> = line
            .split(',')
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .collect();
        let picked: Vec<Value> = tokens
            .iter()
            .map(|token| Value::String(pick(token).unwrap_or_else(|| (*token).to_owned())))
            .collect();
        return (!picked.is_empty()).then_some(Value::Array(picked));
    }
    Some(Value::String(pick(line).unwrap_or_else(|| line.to_owned())))
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn answers_pick_choices_by_number_or_keep_typed_text() {
        let choices = vec!["A (Recommended)".to_owned(), "B".to_owned()];
        assert_eq!(parse_answer("2", &choices, false), Some(json!("B")));
        assert_eq!(
            parse_answer(" 1 ", &choices, false),
            Some(json!("A (Recommended)"))
        );
        assert_eq!(parse_answer("3", &choices, false), Some(json!("3")));
        assert_eq!(
            parse_answer("something else", &choices, false),
            Some(json!("something else"))
        );
        assert_eq!(parse_answer("", &choices, false), None);
        assert_eq!(
            parse_answer("1, 2,custom", &choices, true),
            Some(json!(["A (Recommended)", "B", "custom"]))
        );
        assert_eq!(parse_answer(" , ", &choices, true), None);
        assert_eq!(parse_answer("hello", &[], false), Some(json!("hello")));
    }

    #[test]
    fn control_characters_cannot_reach_the_terminal() {
        assert_eq!(
            printable("ok\u{1b}[31mred\u{7}"),
            "ok\u{fffd}[31mred\u{fffd}"
        );
        assert_eq!(printable("a\tb\nc"), "a\tb\nc");
    }

    #[test]
    fn precheck_policy_uses_argv_rather_than_debug_display_content() {
        // B1 regression: CLI/TUI `precheck_policy` must keep `Ask` (returning `None` so the user
        // is prompted) when `content` is Debug-escaped but `argv` holds a dangerous multiline call.
        let policy = approval_policy::ApprovalPolicy::new(ApprovalSettings::default());
        let req = ApprovalRequest {
            target: "/work".into(),
            content: r#"powershell "ls\nRemove-Item -Recurse -Force C:\\x""#.into(),
            action: hermes_runtime::turn::ApprovalAction::RunCommand,
            timeout_secs: 30,
            argv: Some(vec![
                "powershell".into(),
                "ls\nRemove-Item -Recurse -Force C:\\x".into(),
            ]),
        };
        assert_eq!(precheck_with_policy(&req, &policy), None);
    }
}
