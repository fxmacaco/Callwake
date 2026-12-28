//! Renames a symbol in the whole project, and takes it back if that leads to errors.
//!
//! The language server says what has to change. It can miss places that it does not know, for example
//! in a part of the project that it has not loaded, so the files are checked before and afterwards,
//! together with all that depend on them. Nothing but the name is ever changed, whatever the server
//! asks for, and only in files of the project itself.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::task::spawn_blocking;

use crate::daemon::files::{read_file, read_source_text, MAX_FILE_BYTES};
use crate::daemon::root::{confine_path_in_workspace, Language};
use crate::error::{CallwakeError, Result};
use crate::lsp::diagnostics::{DiagnosticItem, DiagnosticSeverity};
use crate::lsp::encoding::{Position, Range};
use crate::lsp::masking::mask_non_code;
use crate::lsp::uri::uri_to_path;
use crate::lsp::verdict::CheckStatus;
use crate::tools::check::{
    describe_files, execute_check_on, failed_check, format_diagnostic_line, short_reason,
    CheckTarget,
};
use crate::tools::dependents::project_dir;
use crate::tools::impact::FileReferenceCount;
use crate::tools::sources::{is_own_source, read_source_files};
use crate::tools::{
    confine_symbol_query, format_path_display, is_indexing, resolved_symbol, ToolBackend,
};

/// Time for each of the two checks, so that both fit into the minute that MCP clients commonly allow
/// for a call.
const CHECK_LIMIT: Duration = Duration::from_secs(25);

/// Diagnostics compared. More than are ever shown, because all of them count here.
const MAX_COMPARED: usize = 10_000;

/// Errors and mentions listed in a report.
const MAX_LISTED: usize = 10;

/// What became of the request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RenameOutcome {
    Renamed,
    /// All files are as before, because there would be new errors.
    Undone,
    /// Nothing was changed, as requested.
    Planned,
}

/// Result of `rename`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenameSummary {
    pub symbol: String,
    pub new_name: String,
    pub outcome: RenameOutcome,
    /// Number of changed places in each file.
    pub files: Vec<FileReferenceCount>,
    /// Files and directories that are named after the symbol, with their new name.
    pub moved: Vec<(String, String)>,
    /// Errors that were not there before.
    pub new_errors: Vec<DiagnosticItem>,
    /// Places in comments and strings that still have the old name, as `path:line`.
    pub mentions: Vec<String>,
    /// Files that somebody else has changed in the meantime, so that they were not restored.
    pub not_restored: Vec<String>,
    /// How far the check after the change can be relied on. `None` if there was no change.
    pub status: Option<CheckStatus>,
    pub reason: Option<String>,
    /// Number of files that were checked: the changed ones and all that depend on them.
    pub files_checked: usize,
}

/// Renames `symbol` in `file` and everywhere else to `new_name`. With `dry_run`, only tells where.
///
/// If this is dropped before it is done, everything is put back.
pub async fn execute_rename(
    backend: &ToolBackend,
    file: &Path,
    symbol: &str,
    new_name: &str,
    line_hint: Option<u32>,
    dry_run: bool,
) -> Result<RenameSummary> {
    let (file, workspace_root) = confine_symbol_query(file, symbol)?;
    check_name(new_name)?;
    let response = backend
        .request(
            "lsp/rename",
            json!({
                "file": file.display().to_string(),
                "workspace_root": workspace_root.display().to_string(),
                "symbol": symbol,
                "line_hint": line_hint,
                "new_name": new_name
            }),
            true,
        )
        .await?;
    if is_indexing(&response) {
        return Err(refused(
            "the language server is still loading the project and may not know all places yet; \
             retry in a moment",
        ));
    }
    let (symbol, _) = resolved_symbol(&response, symbol)?;
    if symbol == new_name {
        return Err(refused("it already has this name"));
    }
    let plan = Plan::of(&response["edit"], &workspace_root, &symbol, new_name)?;

    let cwd = std::env::current_dir().ok();
    let display = |path: &Path| format_path_display(path, cwd.as_deref());
    let mut summary = RenameSummary {
        files: plan
            .files
            .iter()
            .map(|file| FileReferenceCount {
                path: display(&file.path),
                count: file.places,
            })
            .collect(),
        moved: plan
            .moves
            .iter()
            .map(|(from, to)| (display(from), display(to)))
            .collect(),
        symbol: symbol.clone(),
        new_name: new_name.to_string(),
        outcome: RenameOutcome::Planned,
        new_errors: Vec::new(),
        mentions: Vec::new(),
        not_restored: Vec::new(),
        status: None,
        reason: None,
        files_checked: 0,
    };
    if !dry_run {
        let rename = Rename {
            backend,
            workspace_root: &workspace_root,
            symbol: &symbol,
            new_name,
        };
        rename.run(plan, &mut summary).await?;
    }
    if summary.outcome != RenameOutcome::Undone {
        let project = project_dir(&file, &workspace_root);
        let search = move || mentions(&project, &workspace_root, &symbol);
        let found = spawn_blocking(search).await.map_err(std::io::Error::from)?;
        let found = found.iter();
        summary.mentions = found
            .map(|(path, line)| format!("{}:{line}", display(path)))
            .collect();
    }
    Ok(summary)
}

fn refused(reason: impl std::fmt::Display) -> CallwakeError {
    CallwakeError::Protocol(format!("nothing was renamed: {reason}"))
}

/// Makes sure that `name` is a single word. Whether it is allowed depends on the language, which its
/// server knows best.
fn check_name(name: &str) -> Result<()> {
    let mut chars = name.chars();
    let starts_well = chars
        .next()
        .is_some_and(|c| c.is_alphabetic() || matches!(c, '_' | '$'));
    if starts_well && chars.all(is_word_char) {
        Ok(())
    } else {
        Err(refused(format!("'{name}' is not a name")))
    }
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '$')
}

/// One attempt to rename a symbol.
struct Rename<'a> {
    backend: &'a ToolBackend,
    workspace_root: &'a Path,
    symbol: &'a str,
    new_name: &'a str,
}

/// The errors in some files and all that depend on them.
struct Checked {
    errors: Vec<DiagnosticItem>,
    status: CheckStatus,
    reason: Option<String>,
    files: usize,
}

impl Rename<'_> {
    async fn run(&self, plan: Plan, summary: &mut RenameSummary) -> Result<()> {
        let paths = |moves: &Moves| {
            let files = plan.files.iter().map(|file| moves.new_path(&file.path));
            files.collect::<Vec<_>>()
        };
        let before = self.check(paths(&Moves::default())).await;
        let moves = Moves(plan.moves.clone());
        let after_paths = paths(&moves);
        let write = move || Applied::write(plan);
        let applied = spawn_blocking(write)
            .await
            .map_err(std::io::Error::from)??;
        let after = self.check(after_paths).await;

        summary.status = Some(after.status);
        summary.reason = after.reason.clone();
        summary.files_checked = after.files;
        summary.new_errors = self.new_errors(before.errors, after.errors, &moves);
        if summary.new_errors.is_empty() {
            applied.keep();
            summary.outcome = RenameOutcome::Renamed;
        } else {
            let left = applied.undo();
            let left = left.iter().map(|path| format_path_display(path, None));
            summary.not_restored = left.collect();
            summary.outcome = RenameOutcome::Undone;
        }
        Ok(())
    }

    /// Checks `files` and all that depend on them.
    async fn check(&self, files: Vec<PathBuf>) -> Checked {
        let root = self.workspace_root.to_path_buf();
        let target = spawn_blocking(move || CheckTarget::of_changes(root, files)).await;
        let Ok(Some(mut target)) = target else {
            return Checked {
                errors: Vec::new(),
                status: CheckStatus::Unavailable,
                reason: Some("the changed files cannot be read".to_string()),
                files: 0,
            };
        };
        target.time_limit = CHECK_LIMIT;
        target.max_diagnostics = MAX_COMPARED;
        let summary = execute_check_on(self.backend, &target)
            .await
            .unwrap_or_else(|err| failed_check(None, &err));
        let reason = short_reason(&summary);
        let is_error = |item: &DiagnosticItem| item.severity == DiagnosticSeverity::Error;
        Checked {
            status: summary.status,
            reason,
            files: summary.scope.map_or(0, |scope| scope.files_checked),
            errors: summary.diagnostics.into_iter().filter(is_error).collect(),
        }
    }

    /// Returns the errors that were not there `before`, not even in another line or with the old
    /// name in their message.
    fn new_errors(
        &self,
        before: Vec<DiagnosticItem>,
        after: Vec<DiagnosticItem>,
        moves: &Moves,
    ) -> Vec<DiagnosticItem> {
        let key = |item: &DiagnosticItem, path: Option<PathBuf>| {
            let message = replace_word(&item.message, self.symbol, self.new_name);
            (path, item.code.clone(), message)
        };
        let mut known: HashMap<_, usize> = HashMap::new();
        for item in &before {
            let path = uri_to_path(&item.uri).ok();
            let path = path.map(|path| moves.new_path(&path));
            *known.entry(key(item, path)).or_default() += 1;
        }
        let mut new = after;
        new.retain(|item| {
            let count = known.get_mut(&key(item, uri_to_path(&item.uri).ok()));
            match count {
                Some(count) if *count > 0 => {
                    *count -= 1;
                    false
                }
                _ => true,
            }
        });
        new
    }
}

/// The new text of a file.
#[derive(Debug)]
struct FileChange {
    path: PathBuf,
    old: Vec<u8>,
    new: Vec<u8>,
    /// Number of places that differ.
    places: usize,
}

/// Files and directories with their new name.
#[derive(Debug, Default, Clone)]
struct Moves(Vec<(PathBuf, PathBuf)>);

impl Moves {
    fn new_path(&self, path: &Path) -> PathBuf {
        let mut path = path.to_path_buf();
        for (from, to) in &self.0 {
            if path == *from {
                path.clone_from(to);
            } else if let Ok(rest) = path.strip_prefix(from) {
                path = to.join(rest);
            }
        }
        path
    }
}

/// What the language server wants to change, after making sure that this is only the name.
#[derive(Debug)]
struct Plan {
    files: Vec<FileChange>,
    moves: Vec<(PathBuf, PathBuf)>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TextEdit {
    range: Range,
    new_text: String,
}

impl Plan {
    /// Reads a `WorkspaceEdit`.
    fn of(edit: &Value, root: &Path, symbol: &str, new_name: &str) -> Result<Self> {
        let mut edits: BTreeMap<PathBuf, Vec<TextEdit>> = BTreeMap::new();
        let mut moves: Vec<(PathBuf, PathBuf)> = Vec::new();
        let own_path = |uri: &Value| {
            let path = uri_to_path(uri.as_str().unwrap_or_default())?;
            let path = confine_path_in_workspace(&path, root, root)?;
            if is_own_source(&path, root) {
                Ok(path)
            } else {
                Err(refused(format!(
                    "'{symbol}' is also in {}, which is not part of the project itself",
                    format_path_display(&path, Some(root))
                )))
            }
        };
        let mut add = |uri: &Value, list: &Value, moves: &[(PathBuf, PathBuf)]| -> Result<()> {
            // The file may already go by its new name.
            let new = uri_to_path(uri.as_str().unwrap_or_default())?;
            let old = moves.iter().find(|(_, to)| *to == new);
            let path = match old {
                Some((from, _)) => from.clone(),
                None => own_path(uri)?,
            };
            let list: Vec<TextEdit> = serde_json::from_value(list.clone())?;
            edits.entry(path).or_default().extend(list);
            Ok(())
        };
        if let Some(changes) = edit["documentChanges"].as_array() {
            for change in changes {
                match change["kind"].as_str() {
                    None => add(&change["textDocument"]["uri"], &change["edits"], &moves)?,
                    Some("rename") => {
                        let from = own_path(&change["oldUri"])?;
                        let to = uri_to_path(change["newUri"].as_str().unwrap_or_default())?;
                        moves.push(checked_move(from, &to, symbol, new_name)?);
                    }
                    Some(kind) => {
                        return Err(refused(format!(
                            "the language server also wants to {kind} files"
                        )))
                    }
                }
            }
        } else if let Some(changes) = edit["changes"].as_object() {
            for (uri, list) in changes {
                add(&json!(uri), list, &moves)?;
            }
        }

        let mut files = Vec::new();
        for (path, list) in edits {
            let old = read_file(&path, MAX_FILE_BYTES)?;
            let text = read_source_text(&path)?;
            // Some servers combine changes that are close to each other into one.
            let count = |edit: &TextEdit| find_word(&edit.new_text, new_name).count().max(1);
            let places = list.iter().map(count).sum();
            let new = apply_edits(&text, list)
                .filter(|new| differ_only_in_name(&text, new, symbol, new_name))
                .ok_or_else(|| {
                    refused(format!(
                        "the language server wants to change more than the name in {}, or its \
                         view of the file is outdated",
                        format_path_display(&path, Some(root))
                    ))
                })?;
            if new.as_bytes() != old {
                files.push(FileChange {
                    path,
                    old,
                    new: new.into_bytes(),
                    places,
                });
            }
        }
        if files.is_empty() {
            return Err(refused(format!(
                "the language server knows no place where '{symbol}' could be changed"
            )));
        }
        Ok(Self { files, moves })
    }
}

/// Makes sure that `from` is only renamed from `symbol` to `new_name`, and that nothing is in the way.
fn checked_move(
    from: PathBuf,
    to: &Path,
    symbol: &str,
    new_name: &str,
) -> Result<(PathBuf, PathBuf)> {
    let name = from.file_name().unwrap_or_default().to_string_lossy();
    let expected = match name.split_once('.') {
        Some((stem, end)) if stem == symbol => format!("{new_name}.{end}"),
        None if name == symbol => new_name.to_string(),
        _ => String::new(),
    };
    if expected.is_empty() || to.file_name().is_none_or(|name| *name != *expected) {
        return Err(refused(format!(
            "the language server also wants to move {name}"
        )));
    }
    let new = from.with_file_name(&expected);
    // Only the case of letters may differ, which is the same file on many systems.
    if new.exists() && !expected.eq_ignore_ascii_case(&name) {
        return Err(refused(format!("there already is a file named {expected}")));
    }
    Ok((from, new))
}

/// Returns `text` with the `edits`, or `None` if they do not fit to it.
fn apply_edits(text: &str, mut edits: Vec<TextEdit>) -> Option<String> {
    edits.sort_by_key(|edit| (edit.range.start, edit.range.end));
    let mut starts = vec![0];
    let bytes = text.as_bytes();
    for (at, byte) in bytes.iter().enumerate() {
        if *byte == b'\n' || (*byte == b'\r' && bytes.get(at + 1) != Some(&b'\n')) {
            starts.push(at + 1);
        }
    }
    let offset = |position: Position| {
        let start = *starts.get(usize::try_from(position.line).ok()?)?;
        let mut left = position.character;
        for (at, c) in text[start..].char_indices() {
            if left == 0 {
                return Some(start + at);
            }
            left = left.checked_sub(u32::try_from(c.len_utf16()).ok()?)?;
        }
        (left == 0).then_some(text.len())
    };
    let mut new = String::with_capacity(text.len());
    let mut done = 0;
    for edit in &edits {
        let (start, end) = (offset(edit.range.start)?, offset(edit.range.end)?);
        new.push_str(text.get(done..start)?);
        new.push_str(&edit.new_text);
        done = end.max(start);
    }
    new.push_str(text.get(done..)?);
    Some(new)
}

/// Compares everything but the two names, and what it takes to keep the old one for others, such as
/// `{ price: cost }` or `price as cost`.
fn differ_only_in_name(old: &str, new: &str, symbol: &str, new_name: &str) -> bool {
    let rest = |text: &str| {
        let mut rest: Vec<String> = Vec::new();
        let mut word = String::new();
        for c in text.chars().chain([' ']) {
            if is_word_char(c) {
                word.push(c);
                continue;
            }
            if !word.is_empty() {
                let word = std::mem::take(&mut word);
                if ![symbol, new_name, "as"].contains(&word.as_str()) {
                    rest.push(word);
                }
            }
            if !c.is_whitespace() && c != ':' {
                rest.push(c.to_string());
            }
        }
        rest
    };
    rest(old) == rest(new)
}

/// Replaces `word` where it is not just a part of another one.
fn replace_word(text: &str, word: &str, by: &str) -> String {
    let mut replaced = String::with_capacity(text.len());
    let mut done = 0;
    for at in find_word(text, word) {
        replaced.push_str(&text[done..at]);
        replaced.push_str(by);
        done = at + word.len();
    }
    replaced.push_str(&text[done..]);
    replaced
}

/// Returns true if `text` contains `word` as a whole.
pub(crate) fn contains_word(text: &str, word: &str) -> bool {
    find_word(text, word).next().is_some()
}

/// Returns the offsets at which `word` is in `text` as a whole.
fn find_word<'a>(text: &'a str, word: &'a str) -> impl Iterator<Item = usize> + 'a {
    let found = text.match_indices(word).map(|(at, _)| at);
    found.filter(move |at| {
        !text[..*at].ends_with(is_word_char) && !text[at + word.len()..].starts_with(is_word_char)
    })
}

/// Returns the places in comments and strings of `project` that mention `symbol`, with their 1-based
/// line.
fn mentions(project: &Path, workspace_root: &Path, symbol: &str) -> Vec<(PathBuf, usize)> {
    let (found, lines) = read_source_files(project, workspace_root, |path, text| {
        let mut lines = Vec::new();
        let mut places = find_word(&text, symbol).peekable();
        if places.peek().is_none() {
            return lines;
        }
        if let Ok(language) = Language::from_path(path) {
            let code = mask_non_code(&text, language);
            for at in places {
                if code.get(at..at + symbol.len()) != Some(symbol) {
                    lines.push(text[..at].matches('\n').count() + 1);
                }
            }
        }
        lines.dedup();
        lines
    });
    let places = found.files.into_iter().zip(lines);
    places
        .flat_map(|(path, lines)| lines.into_iter().map(move |line| (path.clone(), line)))
        .collect()
}

/// Files that were changed. They are put back when this is dropped, unless they shall be kept.
struct Applied {
    written: Vec<FileChange>,
    moved: Vec<(PathBuf, PathBuf)>,
}

impl Applied {
    fn write(plan: Plan) -> Result<Self> {
        let mut applied = Self {
            written: Vec::new(),
            moved: Vec::new(),
        };
        // If any of this fails, dropping it restores the others.
        for file in plan.files {
            // Somebody else may have changed it since it was read.
            if fs::read(&file.path)? != file.old {
                return Err(refused(format!(
                    "{} was changed in the meantime",
                    file.path.display()
                )));
            }
            let path = file.path.clone();
            applied.written.push(file);
            let file = &applied.written[applied.written.len() - 1];
            fs::write(&path, &file.new).map_err(|err| CallwakeError::file_access(&path, err))?;
        }
        for (from, to) in plan.moves {
            fs::rename(&from, &to).map_err(|err| CallwakeError::file_access(&from, err))?;
            applied.moved.push((from, to));
        }
        Ok(applied)
    }

    fn keep(mut self) {
        self.written.clear();
        self.moved.clear();
    }

    /// Puts everything back, and returns the files that somebody else has changed since.
    fn undo(mut self) -> Vec<PathBuf> {
        self.restore()
    }

    fn restore(&mut self) -> Vec<PathBuf> {
        while let Some((from, to)) = self.moved.pop() {
            let _ = fs::rename(&to, &from);
        }
        let mut left = Vec::new();
        for file in self.written.drain(..) {
            let is_ours = fs::read(&file.path).is_ok_and(|now| {
                // Only a part of it may have been written.
                now == file.new || file.new.starts_with(&now)
            });
            if !is_ours || fs::write(&file.path, &file.old).is_err() {
                left.push(file.path);
            }
        }
        left
    }
}

impl Drop for Applied {
    fn drop(&mut self) {
        self.restore();
    }
}

/// Formats the report. Its last line says what happened, and how far that was checked.
pub fn format_rename_text(summary: &RenameSummary) -> String {
    let (old, new) = (&summary.symbol, &summary.new_name);
    let places: usize = summary.files.iter().map(|file| file.count).sum();
    let noun = if places == 1 { "place" } else { "places" };
    let extent = format!("{places} {noun} in {}", describe_files(summary.files.len()));
    let mut lines = Vec::new();
    let cwd = std::env::current_dir().ok();
    if summary.outcome == RenameOutcome::Undone {
        let count = summary.new_errors.len();
        let noun = if count == 1 { "error" } else { "errors" };
        lines.push(format!(
            "Not renamed: {old} -> {new} would have led to {count} new {noun}, so all files are as \
             before."
        ));
        let errors = summary.new_errors.iter().take(MAX_LISTED);
        lines.extend(errors.map(|item| format_diagnostic_line(item, cwd.as_deref())));
        if count > MAX_LISTED {
            lines.push(format!("...and {} more", count - MAX_LISTED));
        }
        for path in &summary.not_restored {
            lines.push(format!(
                "WARNING: {path} was changed by something else in the meantime and not restored"
            ));
        }
        lines.push("[status: undone]".to_string());
        return lines.join("\n");
    }
    let verb = match summary.outcome {
        RenameOutcome::Planned => "Would rename",
        _ => "Renamed",
    };
    lines.push(format!("{verb} {old} -> {new}: {extent}."));
    let files = summary.files.iter();
    lines.extend(files.map(|file| format!("  {} ({})", file.path, file.count)));
    let moved = summary.moved.iter();
    lines.extend(moved.map(|(from, to)| format!("  {from} -> {to}")));
    if !summary.mentions.is_empty() {
        let count = summary.mentions.len();
        let mut listed = summary.mentions[..count.min(MAX_LISTED)].join(", ");
        if count > MAX_LISTED {
            listed.push_str(&format!(" and {} more", count - MAX_LISTED));
        }
        lines.push(format!("Still in comments or strings: {listed}"));
    }
    let checked = describe_files(summary.files_checked);
    lines.push(match (summary.status, &summary.reason) {
        (None, _) => "[status: dry run, nothing was changed]".to_string(),
        (Some(CheckStatus::Complete), _) => format!(
            "[status: complete | no new errors in {checked}: the changed ones and all that depend \
             on them]"
        ),
        (Some(status), reason) => format!(
            "[status: {} | renamed without new errors in {checked}, but not everything could be \
             checked: {}]",
            status.label(),
            reason.as_deref().unwrap_or("unknown reason")
        ),
    });
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lsp::uri::path_to_uri;

    fn edit(line: u32, from: u32, to: u32, text: &str) -> Value {
        json!({
            "range": {
                "start": { "line": line, "character": from },
                "end": { "line": line, "character": to }
            },
            "newText": text
        })
    }

    fn apply(text: &str, edits: Vec<Value>) -> Option<String> {
        let edits = edits.into_iter().map(serde_json::from_value);
        apply_edits(text, edits.collect::<std::result::Result<_, _>>().unwrap())
    }

    /// A project with `price.ts` and `cart.ts`, and its canonical root.
    fn project() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        fs::write(root.join("price.ts"), "export const price = 1;\r\n").unwrap();
        fs::write(root.join("cart.ts"), "import { price } from './price';\n").unwrap();
        (tmp, root)
    }

    fn change(root: &Path, name: &str, edits: Vec<Value>) -> Value {
        let uri = path_to_uri(&root.join(name)).unwrap();
        json!({ "textDocument": { "uri": uri, "version": null }, "edits": edits })
    }

    #[test]
    fn edits_are_applied_by_utf16_position() {
        let text = "a\u{1F600}price;\r\nprice\rprice";
        let edits = vec![
            edit(2, 0, 5, "cost"),
            edit(0, 3, 8, "cost"),
            edit(1, 0, 5, "cost"),
        ];
        assert_eq!(apply(text, edits).unwrap(), "a\u{1F600}cost;\r\ncost\rcost");
        // Outside of the text, within a character, and one on top of the other.
        assert_eq!(apply(text, vec![edit(9, 0, 1, "x")]), None);
        assert_eq!(apply(text, vec![edit(0, 0, 99, "x")]), None);
        assert_eq!(apply(text, vec![edit(0, 2, 3, "x")]), None);
        let overlapping = vec![edit(0, 3, 8, "x"), edit(0, 4, 8, "x")];
        assert_eq!(apply(text, overlapping), None);
    }

    #[test]
    fn only_the_name_may_change() {
        let same = |old, new| differ_only_in_name(old, new, "price", "cost");
        assert!(same("let price = price2;", "let cost = price2;"));
        assert!(same("f({ price })", "f({ price: cost })"));
        assert!(same("export { price };", "export { cost as price };"));
        assert!(!same("let price = price2;", "let cost = cost2;"));
        assert!(!same("let price = 1;", "let cost = 2;"));
        assert!(!same("let price = 1;", "let cost = 1; run()"));
        assert!(!same("// price", "price()"));
    }

    #[test]
    fn plan_covers_both_forms_of_an_edit_and_renamed_files() {
        let (_tmp, root) = project();
        let uri = |name: &str| path_to_uri(&root.join(name)).unwrap();
        let old = json!({ "changes": { uri("price.ts"): [edit(0, 13, 18, "cost")] } });
        let plan = Plan::of(&old, &root, "price", "cost").unwrap();
        assert_eq!(plan.files[0].new, b"export const cost = 1;\r\n");

        let new = json!({ "documentChanges": [
            change(&root, "price.ts", vec![edit(0, 13, 18, "cost")]),
            { "kind": "rename", "oldUri": uri("price.ts"), "newUri": uri("cost.ts") },
            change(&root, "cart.ts", vec![edit(0, 9, 14, "cost"), edit(0, 25, 30, "cost")]),
        ] });
        let plan = Plan::of(&new, &root, "price", "cost").unwrap();
        assert_eq!(plan.files.len(), 2);
        let moves = Moves(plan.moves.clone());
        assert_eq!(moves.new_path(&root.join("price.ts")), root.join("cost.ts"));

        let applied = Applied::write(plan).unwrap();
        let read = |name: &str| fs::read_to_string(root.join(name)).unwrap_or_default();
        assert_eq!(read("cost.ts"), "export const cost = 1;\r\n");
        assert_eq!(read("cart.ts"), "import { cost } from './cost';\n");
        assert_eq!(read("price.ts"), "");
        drop(applied);
        assert_eq!(read("price.ts"), "export const price = 1;\r\n");
        assert_eq!(read("cart.ts"), "import { price } from './price';\n");
        assert!(!root.join("cost.ts").exists());
    }

    #[test]
    fn edits_beyond_the_name_or_the_project_are_refused() {
        let (tmp, root) = project();
        let refuse = |edit: Value| {
            let err = Plan::of(&edit, &root, "price", "cost").unwrap_err();
            err.to_string()
        };
        let changes = |changes: Vec<Value>| json!({ "documentChanges": changes });
        let wrong = vec![edit(0, 0, 0, "import 'evil';")];
        let text = refuse(changes(vec![change(&root, "cart.ts", wrong)]));
        assert!(text.contains("more than the name in cart.ts"), "{text}");
        assert!(refuse(json!(null)).contains("knows no place"));
        assert!(refuse(changes(vec![json!({ "kind": "delete" })])).contains("delete files"));

        fs::create_dir_all(root.join("node_modules/lib")).unwrap();
        fs::write(root.join("node_modules/lib/a.ts"), "price").unwrap();
        let edits = || vec![edit(0, 0, 5, "cost")];
        let text = refuse(changes(vec![change(
            &root,
            "node_modules/lib/a.ts",
            edits(),
        )]));
        assert!(text.contains("not part of the project"), "{text}");
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("a.ts"), "price").unwrap();
        refuse(changes(vec![change(outside.path(), "a.ts", edits())]));

        let uri = |name: &str| path_to_uri(&root.join(name)).unwrap();
        let rename =
            |to: &str| json!({ "kind": "rename", "oldUri": uri("price.ts"), "newUri": uri(to) });
        assert!(refuse(changes(vec![rename("other.ts")])).contains("move price.ts"));
        fs::write(root.join("cost.ts"), "").unwrap();
        assert!(refuse(changes(vec![rename("cost.ts")])).contains("already is a file"));
        drop(tmp);
    }

    #[test]
    fn files_changed_by_others_are_not_overwritten() {
        let (_tmp, root) = project();
        let edits = |text| {
            json!({ "documentChanges": [
                change(&root, "cart.ts", vec![edit(0, 9, 14, text)]),
                change(&root, "price.ts", vec![edit(0, 13, 18, text)]),
            ] })
        };
        let plan = Plan::of(&edits("cost"), &root, "price", "cost").unwrap();
        let (cart, price) = (root.join("cart.ts"), root.join("price.ts"));
        // Fails at the second file, and restores the first one.
        fs::write(&price, "new").unwrap();
        assert!(Applied::write(plan).is_err());
        assert_eq!(
            fs::read_to_string(&cart).unwrap(),
            "import { price } from './price';\n"
        );
        assert_eq!(fs::read_to_string(&price).unwrap(), "new");

        fs::write(&price, "export const price = 1;\r\n").unwrap();
        let plan = Plan::of(&edits("cost"), &root, "price", "cost").unwrap();
        let applied = Applied::write(plan).unwrap();
        fs::write(&cart, "newer").unwrap();
        assert_eq!(applied.undo(), std::slice::from_ref(&cart));
        assert_eq!(fs::read_to_string(&cart).unwrap(), "newer");
        assert_eq!(
            fs::read_to_string(&price).unwrap(),
            "export const price = 1;\r\n"
        );
    }

    #[test]
    fn mentions_are_only_searched_in_comments_and_strings() {
        let (_tmp, root) = project();
        let text = "// The price.\nconst a = 'price' + `${price}`;\n// price2\nprice();\n";
        fs::write(root.join("cart.ts"), text).unwrap();
        let found = mentions(&root, &root, "price");
        let cart = root.join("cart.ts");
        assert_eq!(found, [(cart.clone(), 1), (cart, 2)]);
    }

    #[test]
    fn names_are_single_words() {
        for name in ["cost", "_a1", "$x", "größe"] {
            assert!(check_name(name).is_ok(), "{name}");
        }
        for name in ["", "1a", "a b", "a-b", "a.b", "a;"] {
            assert!(check_name(name).is_err(), "{name}");
        }
    }
}
