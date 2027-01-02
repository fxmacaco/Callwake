//! What is special about `kotlin-lsp` of JetBrains.
//!
//! It offers changes in a format of its own, which only it can apply, or asks for them to be
//! applied while it runs a command.

use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::error::{CallwakeError, Result};
use crate::lsp::client::LspClient;
use crate::lsp::data::prepare_data_dir;
use crate::lsp::uri::{display_path, uri_to_path};

/// Command that applies the change in its arguments.
const APPLY_COMMAND: &str = "applyModCommand";

/// Command that sorts the imports of a file and removes those that nothing uses.
pub const ORGANIZE_COMMAND: &str = "kotlin.organize.imports";

/// Command that returns once the project is loaded and all changes of files are taken into account.
const WAIT_COMMAND: &str = "wait-for-highwatermark";

/// Under load, [`WAIT_COMMAND`] may overtake changes that the server was told about just before.
const RECENT_CHANGE: Duration = Duration::from_secs(2);

/// Time between two looks at a project that is still loading.
const RECHECK_INTERVAL: Duration = Duration::from_millis(100);

/// How long a server that could not import the build is kept if that may work the next time.
const RECONNECT_DELAY: Duration = Duration::from_secs(60);

/// Returns true if the import of the build failed because Gradle could not be reached, which is not
/// the fault of the project: its process was stopped, or it was not downloaded yet.
pub(super) fn has_lost_connection(message: &str) -> bool {
    message.starts_with("Unable to import") && message.contains(".GradleConnectionException")
}

/// Only one server at a time can use such a directory, and the one that it takes by itself may
/// belong to an editor with the same project.
pub fn initialization_options(root: &Path) -> Result<Value> {
    let data = prepare_data_dir("kotlin-lsp", root)?;
    Ok(json!({ "indexDir": display_path(&data.join("index")) }))
}

/// Returns the argument for the directory of its settings. Without it, the server makes a new one
/// among the temporary files at every start, and never deletes it.
pub fn extra_args(root: &Path, args: &[String]) -> Result<Option<String>> {
    const OPTION: &str = "--system-path";
    if args.iter().any(|arg| arg.starts_with(OPTION)) {
        return Ok(None);
    }
    let data = prepare_data_dir("kotlin-lsp", root)?;
    let path = display_path(&data.join("system"));
    Ok(Some(format!("{OPTION}={path}")))
}

/// Returns the change that `command` would make in the file `uri` with the content `text`, as a
/// `WorkspaceEdit`. `None` if it would do anything else.
pub fn offered_edit(command: &Value, uri: &str, text: &str) -> Option<Value> {
    let change = &command["arguments"][0];
    let is_text = change["kind"].as_str()?.ends_with(".UpdateFileText");
    if command["command"] != APPLY_COMMAND || !is_text {
        return None;
    }
    // It has two slashes too few on Windows.
    let file = change["fileUrl"].as_str()?.strip_prefix("file://")?;
    let file = format!("file:///{}", file.trim_start_matches('/'));
    if uri_to_path(&file).ok()? != uri_to_path(uri).ok()? {
        return None;
    }
    let edits = change["edits"].as_array()?.iter().map(|edit| {
        let range = json!({
            "start": position_at(text, edit["from"].as_u64()?)?,
            "end": position_at(text, edit["to"].as_u64()?)?
        });
        Some(json!({ "range": range, "newText": edit["text"].as_str()? }))
    });
    let edits: Vec<Value> = edits.collect::<Option<_>>()?;
    Some(json!({ "changes": { uri: edits } }))
}

/// Turns an offset in UTF-16 units into a position. Any end of a line counts as one.
fn position_at(text: &str, offset: u64) -> Option<Value> {
    let (mut line, mut character, mut left) = (0, 0, offset);
    let mut chars = text.chars().peekable();
    while left > 0 {
        let c = chars.next()?;
        if c == '\r' && chars.peek() == Some(&'\n') {
            continue;
        }
        let units = c.len_utf16() as u64;
        left = left.checked_sub(units)?;
        character += units;
        if matches!(c, '\n' | '\r') {
            (line, character) = (line + 1, 0);
        }
    }
    Some(json!({ "line": line, "character": character }))
}

impl LspClient {
    /// Ends a server that could not import the build because it did not reach Gradle, so that a new
    /// one tries again. It would not do so on its own. If that goes on, it is not done all the time.
    pub(super) fn check_connection(&self) -> Result<()> {
        let is_lost = self.progress().has_lost_connection();
        if is_lost && self.initialized_at().elapsed() > RECONNECT_DELAY {
            return Err(self.give_up("the connection to Gradle was lost during the import"));
        }
        Ok(())
    }

    /// Waits until the server knows the project and all changes. Returns false if that takes until
    /// `deadline`.
    ///
    /// For seconds after it has reported to be done with loading, it finds no errors in anything.
    pub(crate) async fn settle_kotlin(&self, deadline: Instant) -> Result<bool> {
        let is_recent = |at: Instant| at.elapsed() < RECENT_CHANGE;
        let mut rounds = if self.told_at().is_some_and(is_recent) {
            2
        } else {
            1
        };
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(false);
            }
            let params = json!({ "command": WAIT_COMMAND, "arguments": [] });
            let method = "workspace/executeCommand";
            match self.request_within(method, params, left).await {
                Ok(state) if state["importPending"] == true => {}
                Ok(_) => rounds -= 1,
                // Not every version has it.
                Err(CallwakeError::LspRpc { .. }) if self.progress().has_running_work() => {}
                Err(CallwakeError::LspRpc { .. }) => return Ok(true),
                Err(CallwakeError::Timeout(_)) => return Ok(false),
                Err(err) => return Err(err),
            }
            if rounds == 0 {
                return Ok(true);
            }
            tokio::time::sleep(RECHECK_INTERVAL).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lost_connections_are_no_fault_of_the_project() {
        let message = |cause: &str| {
            format!(
                "Unable to import a Gradle project: java.util.concurrent.ExecutionException: \
                 org.gradle.tooling.{cause}: Could not run phased build action using connection to \
                 Gradle distribution 'https://services.gradle.org/distributions/gradle-9.8.2-bin.zip'"
            )
        };
        assert!(has_lost_connection(&message("GradleConnectionException")));
        let broken = "Unable to import a Gradle project: java.util.concurrent.ExecutionException: \
                      org.gradle.tooling.BuildActionFailureException: The supplied phased action \
                      failed with an exception.";
        assert!(!has_lost_connection(broken));
    }

    #[test]
    fn offered_changes_are_translated() {
        let root = if cfg!(windows) { "C:/" } else { "/" };
        let uri = format!("file:///{}shop/Cart.kt", root.trim_start_matches('/'));
        let command = |kind: &str, file: &str| {
            let edits = json!([{ "from": 14, "to": 16, "text": "import shop.tax.total\n" }]);
            let change = json!({ "kind": kind, "fileUrl": file, "edits": edits });
            json!({ "command": "applyModCommand", "arguments": [change, {}] })
        };
        let file = format!("file://{root}shop/Cart.kt");
        let text = "package shop\r\n\r\n\u{1F600}\r\nclass Cart\r\n";
        let edit = offered_edit(&command("a.UpdateFileText", &file), &uri, text).unwrap();
        let expected = json!({
            "start": { "line": 2, "character": 0 }, "end": { "line": 2, "character": 2 }
        });
        assert_eq!(edit["changes"][&uri][0]["range"], expected);

        let other = format!("file://{root}shop/Price.kt");
        for (kind, file) in [("a.CreateFile", &file), ("a.UpdateFileText", &other)] {
            assert_eq!(offered_edit(&command(kind, file), &uri, text), None);
        }
        assert_eq!(
            position_at("a\nb", 2),
            Some(json!({ "line": 1, "character": 0 }))
        );
        assert_eq!(position_at("a\nb", 4), None);
    }
}
