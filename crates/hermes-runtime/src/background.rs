//! What goes on between the turns of a conversation: commands started with
//! `terminal(background=true)` and subagents started with `delegate_task(background=true)`.
//!
//! A conversation is known by its state scope. What ends leaves a report, which reaches the model
//! with the next tool result, with the next message, or in a turn that the interface starts.

use std::sync::{LazyLock, Mutex};

use crate::{delegation, process};

struct Report {
    owner: String,
    text: String,
    /// Whether an idle conversation goes on because of it.
    wakes: bool,
}

static REPORTS: LazyLock<Mutex<Vec<Report>>> = LazyLock::new(|| Mutex::new(Vec::new()));

fn push(owner: &str, text: String, wakes: bool) {
    let mut reports = REPORTS.lock().unwrap_or_else(|p| p.into_inner());
    reports.push(Report {
        owner: owner.to_owned(),
        text,
        wakes,
    });
}

pub(crate) fn report_subagents(owner: &str, text: &str) {
    push(
        owner,
        format!("[BACKGROUND SUBAGENT NOTIFICATION]\n{text}"),
        true,
    );
}

/// The reports that wait for the conversation, for its model. They are not given out again.
pub fn take_reports(owner: &str) -> Option<String> {
    let mut blocks = Vec::new();
    let processes = process::drain_notifications(owner);
    if !processes.is_empty() {
        blocks.push(format!(
            "[BACKGROUND PROCESS NOTIFICATION]\n{}",
            processes.join("\n\n")
        ));
    }
    let mut reports = REPORTS.lock().unwrap_or_else(|p| p.into_inner());
    reports.retain(|report| {
        let other = report.owner != owner;
        if !other {
            blocks.push(report.text.clone());
        }
        other
    });
    (!blocks.is_empty()).then(|| blocks.join("\n\n"))
}

/// The turn that took `reports` failed and is not kept: the next one gets them.
pub fn return_reports(owner: &str, reports: String) {
    push(owner, reports, false);
}

/// How much runs in the background, and whether a report should start a turn.
pub fn activity(owner: &str) -> (usize, bool) {
    let (processes, reported) = process::activity(owner);
    let wakes = REPORTS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .any(|report| report.owner == owner && report.wakes);
    let subagents = delegation::background_goals(owner).len();
    (processes + subagents, reported || wakes)
}

/// One line for each command and subagent that runs in the background.
pub fn list(owner: &str) -> Vec<String> {
    let commands = process::running(owner).into_iter();
    let subagents = delegation::background_goals(owner).into_iter();
    commands
        .map(|command| format!("command: {command}"))
        .chain(subagents.map(|goal| format!("subagent: {goal}")))
        .collect()
}

/// The person stops everything in the background. The model learns it with the next message.
pub async fn stop(owner: &str) -> usize {
    let stopped = list(owner);
    delegation::abort_background(owner);
    process::stop_all(owner).await;
    if !stopped.is_empty() {
        let text = format!(
            "[BACKGROUND NOTIFICATION]\nThe user has stopped this background work; do not start it again unless asked:\n{}",
            stopped.join("\n")
        );
        push(owner, text, false);
    }
    stopped.len()
}

/// The conversation starts anew: its subagents are stopped, and nothing it began reports to the
/// next one. Commands such as a development server go on.
pub(crate) fn forget(owner: &str) {
    delegation::forget_conversation(owner);
    process::silence(owner);
    REPORTS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .retain(|report| report.owner != owner);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_are_given_out_once_and_only_to_their_conversation() {
        report_subagents("bg-a", "done");
        assert_eq!(activity("bg-a"), (0, true));
        assert_eq!(activity("bg-b"), (0, false));
        assert_eq!(take_reports("bg-b"), None);
        let taken = take_reports("bg-a").unwrap();
        assert!(taken.ends_with("NOTIFICATION]\ndone"), "{taken}");
        assert_eq!(take_reports("bg-a"), None);

        // Given back after a failed turn, they wait for the person and start no turn.
        return_reports("bg-a", taken.clone());
        assert_eq!(activity("bg-a"), (0, false));
        assert_eq!(take_reports("bg-a"), Some(taken));

        report_subagents("bg-a", "late");
        forget("bg-a");
        assert_eq!(take_reports("bg-a"), None);
    }
}
