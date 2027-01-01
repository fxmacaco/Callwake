//! Answers the hooks of Claude Code: `PostToolUse`, so that the model sees the result of a check
//! right after its edit, and `Stop`, so that it does not finish while there are errors. See
//! [`crate::tools::guard`] for the latter, which also needs `UserPromptSubmit`, and
//! [`crate::tools::before`] for `PreToolUse`.
//!
//! Claude Code writes an event to the standard input. Of the output of a hook, the model only gets
//! what is in a JSON answer with exit code 0. The text of `callwake hook --file` would not reach it.

use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Value};

use crate::daemon::root::Language;
use crate::error::{CallwakeError, Result};
use crate::lsp::uri::display_path;
use crate::lsp::verdict::CheckStatus;
use crate::tools::guard::{self, Session};
use crate::tools::hook::check_edited_file;
use crate::tools::{before, confine_to_workspace_of};

/// The only event that comes after an edit and names the file.
const EVENT: &str = "PostToolUse";

/// Comes before Claude reads or edits a file, and can keep it from that.
const BEFORE_EVENT: &str = "PreToolUse";

/// Comes before Claude ends its turn, and can keep it from that.
const STOP_EVENT: &str = "Stop";

/// Comes when the user sends a message.
const PROMPT_EVENT: &str = "UserPromptSubmit";

/// Label of the client in the statistics.
pub(crate) const CLIENT: &str = "Claude Code";

/// Directory in which the session was started. The current one changes with it.
const PROJECT_DIR_ENV: &str = "CLAUDE_PROJECT_DIR";

/// Events contain the text of the file before and after the edit.
const MAX_EVENT_BYTES: u64 = 64 * 1024 * 1024;

/// Claude Code replaces what is longer than 10,000 characters with the name of a file.
const MAX_CONTEXT_CHARS: usize = 8_000;

/// Messages of TypeScript can spell out types over many pages.
const MAX_LINE_CHARS: usize = 1_000;

/// Reads an event from the standard input, checks what it is about and prints the answer.
///
/// Prints nothing if the event is not about a source file, because the hook runs after every edit.
/// Fails if this is not an event that it can answer, since the hook is then set up wrong.
pub async fn execute_claude_hook(max_wait: Duration) -> Result<()> {
    let event = tokio::task::spawn_blocking(read_event)
        .await
        .map_err(io::Error::from)??;
    match event["hook_event_name"].as_str() {
        // Whatever this event prints would become part of the message of the user.
        Some(PROMPT_EVENT) => return guard::begin_turn(&event, session_dirs(&event)?).await,
        Some(STOP_EVENT) => {
            let dirs = session_dirs(&event)?;
            return match guard::review(&event, &dirs, max_wait).await? {
                Some(answer) => print_answer(&answer),
                None => Ok(()),
            };
        }
        Some(BEFORE_EVENT) => {
            let file = event.pointer("/tool_input/file_path");
            let Some(file) = file.and_then(Value::as_str).map(PathBuf::from) else {
                return Ok(());
            };
            if Language::from_path(&file).is_err() {
                return Ok(());
            }
            let Some(base) = base_dir(&file)? else {
                return Ok(());
            };
            return match before::prepare(&event, &file, &base, &session_dirs(&event)?).await {
                Some(answer) => print_answer(&answer),
                None => Ok(()),
            };
        }
        _ => {}
    }
    let Some(file) = edited_file(&event)? else {
        return Ok(());
    };
    let Ok(language) = Language::from_path(&file) else {
        return Ok(());
    };
    let report = match base_dir(&file)? {
        Some(dir) => {
            let session = Session::of(&event);
            if let Some(session) = &session {
                // The check is worth more than the memory of it.
                let _ = session.record_edit(&file);
            }
            let known = session
                .as_ref()
                .map(before::known_errors)
                .unwrap_or_default();
            let report = check_edited_file(&dir, &file, max_wait, Some(CLIENT), &known).await;
            if let (CheckStatus::Unavailable, Some(reason)) = (report.status, &report.reason) {
                let reason = format!("{}: {reason}", language.display_name());
                if session.is_some_and(|session| !session.is_new(&reason)) {
                    return Ok(());
                }
            }
            report.text
        }
        // Nothing unusual, for example for a script in a temporary directory.
        None => format!(
            "[callwake] unavailable: {} was not checked: it is outside of the project\n",
            display_path(&file)
        ),
    };
    let answer = json!({
        "hookSpecificOutput": {
            "hookEventName": EVENT,
            "additionalContext": shorten(&report),
        }
    });
    print_answer(&answer)
}

fn print_answer(answer: &Value) -> Result<()> {
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "{answer}")?;
    stdout.flush()?;
    Ok(())
}

/// Returns the directories that a session works in: where it is now, and where it was started.
fn session_dirs(event: &Value) -> Result<Vec<PathBuf>> {
    let current = event["cwd"].as_str().map(PathBuf::from);
    let current = current.filter(|dir| dir.is_absolute());
    let project = std::env::var_os(PROJECT_DIR_ENV).map(PathBuf::from);
    let mut dirs = vec![current.unwrap_or(std::env::current_dir()?)];
    dirs.extend(project.filter(|dir| dir.is_absolute()));
    Ok(dirs)
}

fn read_event() -> Result<Value> {
    let not_an_event = |reason: &str| {
        CallwakeError::Protocol(format!(
            "expected an event from Claude Code on the standard input: {reason}"
        ))
    };
    let stdin = io::stdin();
    if stdin.is_terminal() {
        return Err(not_an_event("it is a terminal"));
    }
    let mut raw = Vec::new();
    stdin
        .lock()
        .take(MAX_EVENT_BYTES + 1)
        .read_to_end(&mut raw)?;
    if raw.len() as u64 > MAX_EVENT_BYTES {
        return Err(not_an_event("it is too long"));
    }
    serde_json::from_slice(&raw).map_err(|err| not_an_event(&err.to_string()))
}

/// Returns the file that `event` is about, if any. Tools such as `Bash` do not name one.
fn edited_file(event: &Value) -> Result<Option<PathBuf>> {
    let name = event.get("hook_event_name").and_then(Value::as_str);
    if name != Some(EVENT) {
        return Err(CallwakeError::Protocol(format!(
            "'callwake hook --claude' only answers {EVENT}, {BEFORE_EVENT}, {STOP_EVENT} and \
             {PROMPT_EVENT} events, not {}",
            name.unwrap_or("one without a name")
        )));
    }
    let file = ["/tool_input/file_path", "/tool_response/filePath"]
        .iter()
        .find_map(|field| event.pointer(field)?.as_str());
    Ok(file.map(PathBuf::from))
}

/// Returns the directory whose workspace `file` is checked in: the current one, or else that of the
/// session. Returns `None` if the file is in neither of them.
fn base_dir(file: &Path) -> Result<Option<PathBuf>> {
    // Any other problem, such as a missing file, is for the check to report.
    let is_inside = |dir: &PathBuf| {
        let confined = confine_to_workspace_of(dir, file);
        !matches!(confined, Err(CallwakeError::SecurityPolicy(_)))
    };
    let current = std::env::current_dir()?;
    if is_inside(&current) {
        return Ok(Some(current));
    }
    let project = std::env::var_os(PROJECT_DIR_ENV).map(PathBuf::from);
    Ok(project.filter(|dir| dir.is_absolute() && is_inside(dir)))
}

/// Cuts `report` to what Claude Code passes on, and says so.
pub(crate) fn shorten(report: &str) -> String {
    let mut text = String::new();
    let mut length = 0;
    let mut left_out = 0;
    for line in report.lines() {
        let mut line: String = match line.char_indices().nth(MAX_LINE_CHARS) {
            Some((end, _)) => format!("{}...", &line[..end]),
            None => line.to_string(),
        };
        line.push('\n');
        // The limit is about UTF-16, as everything in JavaScript.
        let units = line.encode_utf16().count();
        if length + units > MAX_CONTEXT_CHARS {
            left_out += 1;
        } else {
            length += units;
            text.push_str(&line);
        }
    }
    if left_out > 0 {
        text.push_str(&format!("  ...and {left_out} more lines\n"));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_is_taken_from_the_input_or_the_response() {
        let event = |fields: Value| {
            let mut event = json!({ "hook_event_name": "PostToolUse" });
            for (name, value) in fields.as_object().unwrap() {
                event[name] = value.clone();
            }
            edited_file(&event).unwrap()
        };
        let file = Some(PathBuf::from("/repo/a.ts"));
        let input = json!({ "tool_input": { "file_path": "/repo/a.ts" } });
        assert_eq!(event(input), file);
        let response = json!({ "tool_input": {}, "tool_response": { "filePath": "/repo/a.ts" } });
        assert_eq!(event(response), file);
        assert_eq!(event(json!({ "tool_input": { "command": "ls" } })), None);
        assert_eq!(event(json!({ "tool_response": "done" })), None);
    }

    #[test]
    fn other_events_are_errors() {
        for event in [
            json!({ "hook_event_name": "PreToolUse", "tool_input": { "file_path": "/a.ts" } }),
            json!({ "tool_input": { "file_path": "/a.ts" } }),
            json!([]),
        ] {
            let error = edited_file(&event).unwrap_err().to_string();
            assert!(error.contains("PostToolUse"), "{error}");
        }
    }

    #[test]
    fn long_reports_are_cut_to_the_limit_and_say_so() {
        let short = "[callwake] complete: 1 error in a.ts (only this file)\n  L1:1 wrong\n";
        assert_eq!(shorten(short), short);

        // Two UTF-16 units and four bytes each.
        let message = "\u{1F600}".repeat(MAX_LINE_CHARS + 1);
        let long = format!(
            "[callwake] complete: 20 errors\n{}",
            format!("{message}\n").repeat(20)
        );
        let text = shorten(&long);
        assert!(text.starts_with("[callwake] complete: 20 errors\n"));
        assert!(text.contains("\u{1F600}...\n"), "{text}");
        assert!(text.ends_with("  ...and 17 more lines\n"), "{text}");
        assert!(text.encode_utf16().count() < 10_000);
    }
}
