//! Deletes a function, a type or the like, unless something still uses it.
//!
//! The language server says who uses it. What it does not know, such as a name in a string, is
//! listed, and like after any other change, new errors take everything back.

use std::path::{Path, PathBuf};

use serde::Serialize;
use tokio::task::spawn_blocking;

use crate::daemon::files::{read_file, read_source_text, MAX_FILE_BYTES};
use crate::daemon::root::Language;
use crate::error::Result;
use crate::lsp::diagnostics::DiagnosticItem;
use crate::lsp::masking::mask_non_code;
use crate::lsp::verdict::CheckStatus;
use crate::tools::callers::uses_of;
use crate::tools::check::format_diagnostic_line;
use crate::tools::dependents::project_dir;
use crate::tools::edits::{
    describe_check, describe_list, push_limited, push_obstacles, refused, ChangeOutcome, Edits,
    FileChange, Judge,
};
use crate::tools::outline::{symbols_of, OutlineSymbol};
use crate::tools::rename::{contains_word, find_word, mentions};
use crate::tools::sources::{is_own_source, read_other_files};
use crate::tools::{confine_symbol_query, format_path_display, SourceLines, ToolBackend};

/// Result of `delete`.
#[derive(Debug, Serialize)]
pub struct DeleteSummary {
    pub symbol: String,
    pub kind: String,
    /// `undone` if nothing was deleted.
    pub outcome: ChangeOutcome,
    /// The deleted lines, as `path:first-last`.
    pub places: Vec<String>,
    /// Who still uses it, as `path:line` with the code. If there is anybody, nothing is deleted.
    pub used_by: Vec<String>,
    /// Errors that were not there before.
    pub new_errors: Vec<DiagnosticItem>,
    /// What nobody needs any more now, such as an import.
    pub now_unused: Vec<DiagnosticItem>,
    /// Places in comments, strings and other files that still have the name, as `path:line`.
    pub mentions: Vec<String>,
    /// Files that somebody else has changed in the meantime, so that they were not restored.
    pub not_restored: Vec<String>,
    /// How far the check after the change can be relied on. `None` if there was no change.
    pub status: Option<CheckStatus>,
    pub reason: Option<String>,
    /// Number of files that were checked: the changed ones and all that depend on them.
    pub files_checked: usize,
}

/// Deletes `symbol` from `file` unless it is used. With `dry_run`, only tells what would happen.
///
/// If this is dropped before it is done, everything is put back.
pub async fn execute_delete(
    backend: &ToolBackend,
    file: &Path,
    symbol: &str,
    line_hint: Option<u32>,
    dry_run: bool,
) -> Result<DeleteSummary> {
    let (file, root) = confine_symbol_query(file, symbol)?;
    if !is_own_source(&file, &root) {
        return Err(refused("the file is not part of the project itself"));
    }
    let uses = uses_of(backend, &file, symbol, line_hint, &root).await?;
    if uses.indexing {
        return Err(refused(
            "the language server is still loading the project and may not know all uses yet; \
             retry in a moment",
        ));
    }
    let (symbols, _) = symbols_of(backend, &file, &root).await?;
    let text = read_source_text(&file)?;
    let language = Language::from_path(&file)?;
    let found = Definition::find(&symbols, &uses.name, uses.line).ok_or_else(|| {
        refused(format!(
            "line {} is not where '{}' is defined",
            uses.line, uses.name
        ))
    })?;
    found.check(&text, language).map_err(refused)?;
    let mut places = vec![(file.clone(), found.lines(&text, language))];
    let kind = found.symbol.kind.clone();

    // A second look at what uses it: other declarations of the same function are no uses.
    let is_c = matches!(language, Language::C | Language::Cpp);
    let mut used: Vec<(PathBuf, u32)> = Vec::new();
    let mut others: Vec<(PathBuf, Vec<OutlineSymbol>, String)> =
        vec![(file.clone(), symbols.clone(), text)];
    for found_use in &uses.uses {
        let is_inside = places.iter().any(|(path, (start, end))| {
            *path == found_use.file && (*start..=*end).contains(&found_use.line)
        });
        if is_inside {
            continue;
        }
        if is_c && !others.iter().any(|(path, ..)| *path == found_use.file) {
            let (symbols, _) = symbols_of(backend, &found_use.file, &root).await?;
            let text = read_source_text(&found_use.file)?;
            others.push((found_use.file.clone(), symbols, text));
        }
        let other = others.iter().find(|(path, ..)| *path == found_use.file);
        let declaration = other.and_then(|(path, symbols, text)| {
            let other = Definition::find(symbols, &uses.name, found_use.line)?;
            let is_same = other.qualified_name() == found.qualified_name()
                && is_own_source(path, &root)
                && other.check(text, language).is_ok();
            is_same.then(|| (path.clone(), other.lines(text, language)))
        });
        match declaration {
            Some(place) => places.push(place),
            None => used.push((found_use.file.clone(), found_use.line)),
        }
    }
    used.sort();
    used.dedup();

    let cwd = std::env::current_dir().ok();
    let display = |path: &Path| format_path_display(path, cwd.as_deref());
    let mut source = SourceLines::new(&root);
    let mut summary = DeleteSummary {
        symbol: uses.name.clone(),
        kind,
        outcome: ChangeOutcome::Planned,
        places: places
            .iter()
            .map(|(path, (start, end))| {
                let lines = if start == end {
                    start.to_string()
                } else {
                    format!("{start}-{end}")
                };
                format!("{}:{lines}", display(path))
            })
            .collect(),
        used_by: used
            .iter()
            .map(|(path, line)| {
                let code = source.lines(path).get(*line as usize - 1);
                let code = code.map_or("", |code| code.trim());
                format!("{}:{line}  {code}", display(path))
            })
            .collect(),
        new_errors: Vec::new(),
        now_unused: Vec::new(),
        mentions: Vec::new(),
        not_restored: Vec::new(),
        status: None,
        reason: None,
        files_checked: 0,
    };
    if !used.is_empty() {
        summary.outcome = ChangeOutcome::Undone;
        return Ok(summary);
    }
    if !dry_run {
        let judge = Judge {
            backend,
            workspace_root: &root,
            label: format!("delete {} from {}", uses.name, display(&file)),
            normalize: &str::to_string,
            tolerates: is_about_unused,
        };
        let attempt = judge.attempt(without(&places)?, Vec::new).await?;
        summary.outcome = if attempt.is_kept {
            ChangeOutcome::Done
        } else {
            ChangeOutcome::Undone
        };
        summary.new_errors = attempt.new_errors;
        summary.now_unused = attempt.tolerated;
        summary.not_restored = attempt.not_restored;
        summary.status = Some(attempt.status);
        summary.reason = attempt.reason;
        summary.files_checked = attempt.files_checked;
    }
    if summary.outcome != ChangeOutcome::Undone {
        let project = project_dir(&file, &root);
        let name = uses.name;
        let search = move || {
            let mut found = mentions(&project, &root, &name);
            found.extend(named_elsewhere(&project, &root, &name));
            // The comments of what is deleted do not stay.
            found.retain(|(path, line)| {
                !dry_run
                    || !places.iter().any(|(place, (start, end))| {
                        place == path && (*start as usize..=*end as usize).contains(line)
                    })
            });
            found
        };
        let found = spawn_blocking(search).await.map_err(std::io::Error::from)?;
        summary.mentions = found
            .iter()
            .map(|(path, line)| format!("{}:{line}", display(path)))
            .collect();
    }
    Ok(summary)
}

/// Returns the places with `name` in files that are no source code, with their 1-based line.
fn named_elsewhere(project: &Path, root: &Path, name: &str) -> Vec<(PathBuf, usize)> {
    let (files, lines) = read_other_files(project, root, |_, text| {
        let lines = text.lines().zip(1..);
        let lines = lines.filter(|(line, _)| contains_word(line, name));
        lines.map(|(_, number)| number).collect::<Vec<usize>>()
    });
    let places = files.into_iter().zip(lines);
    places
        .flat_map(|(path, lines)| lines.into_iter().map(move |line| (path.clone(), line)))
        .collect()
}

/// Tells whether a diagnostic is about something that nobody uses. That is no reason to keep what
/// used it, not even in Go, where it is an error.
fn is_about_unused(item: &DiagnosticItem) -> bool {
    const PHRASES: [&str; 8] = [
        "never used",
        "never read",
        "never constructed",
        "unused import",
        "unused variable",
        "imported and not used",
        "declared and not used",
        "is not accessed",
    ];
    let message = item.message.to_lowercase();
    PHRASES.iter().any(|phrase| message.contains(phrase))
}

/// Lines above and below a name that may tell whether it replaces something.
const MAX_ANNOTATION_LINES: usize = 12;

/// Something in the outline of a file.
pub(crate) struct Definition<'a> {
    pub(crate) symbol: &'a OutlineSymbol,
    /// What it is in, the outermost first.
    pub(crate) around: Vec<&'a OutlineSymbol>,
    /// Everything else in the file, except for what is in it.
    others: Vec<&'a OutlineSymbol>,
}

impl<'a> Definition<'a> {
    /// Returns what has `name` in the 1-based `line`.
    pub(crate) fn find(symbols: &'a [OutlineSymbol], name: &str, line: u32) -> Option<Self> {
        let mut found: Option<(&OutlineSymbol, Vec<&OutlineSymbol>)> = None;
        for symbol in symbols {
            symbol.walk(&mut Vec::new(), &mut |symbol, around| {
                if symbol.name_line == line && symbol.bare_name() == name {
                    found.get_or_insert_with(|| (symbol, around.to_vec()));
                }
            });
        }
        let (symbol, around) = found?;
        let mut others = Vec::new();
        for top in symbols {
            top.walk(&mut Vec::new(), &mut |other, outer| {
                let is_part = |one: &&OutlineSymbol| std::ptr::eq(*one, symbol);
                if !is_part(&other) && !outer.iter().any(is_part) {
                    others.push(other);
                }
            });
        }
        Some(Self {
            symbol,
            around,
            others,
        })
    }

    /// Returns the name with those of everything around it. C++ allows to write a part of them
    /// before the name instead.
    fn qualified_name(&self) -> String {
        let clean = |symbol: &OutlineSymbol| {
            let name = symbol.name.split('(').next().unwrap_or_default();
            name.trim().to_string()
        };
        let around = self.around.iter().map(|symbol| clean(symbol));
        let names: Vec<String> = around.chain([clean(self.symbol)]).collect();
        names.join("::")
    }

    /// Returns why it cannot be deleted by itself, if that is the case.
    fn check(&self, text: &str, language: Language) -> std::result::Result<(), String> {
        let name = &self.symbol.name;
        let kind = self.symbol.kind.as_str();
        if matches!(kind, "file" | "mod" | "namespace" | "pkg") {
            return Err(format!("'{name}' is a {kind}, which contains others"));
        }
        let (start, end) = (self.symbol.start_line, self.symbol.end_line);
        let neighbor = self.others.iter().find(|other| {
            let is_around = self
                .around
                .iter()
                .any(|around| std::ptr::eq(*around, **other));
            if is_around {
                // Its first and last lines have to stay.
                let modules = ["file", "mod", "namespace", "pkg"];
                !modules.contains(&other.kind.as_str())
                    && [other.start_line, other.name_line, other.end_line]
                        .iter()
                        .any(|line| (start..=end).contains(line))
            } else {
                other.start_line <= end && start <= other.end_line
            }
        });
        if let Some(neighbor) = neighbor {
            return Err(format!(
                "'{name}' shares its lines with '{}'",
                neighbor.name
            ));
        }

        let code = mask_non_code(text, language);
        let code: Vec<&str> = code.lines().collect();
        let own = code.get(start as usize - 1..end as usize);
        let own = own.ok_or("the outline of the file is outdated")?.join("\n");
        let count = |signs: [char; 3]| own.matches(signs).count();
        if count(['(', '[', '{']) != count([')', ']', '}']) {
            return Err(format!("'{name}' is only a part of a statement"));
        }
        let is_value = !self.symbol.is_function() && !self.symbol.is_container();
        let is_function = ["=>", "function", "lambda", "func"]
            .iter()
            .any(|sign| own.contains(sign));
        if is_value && own.contains('(') && !is_function {
            return Err(format!(
                "code runs to compute '{name}', which may matter to others"
            ));
        }
        if self.is_replacement(&code, language) {
            return Err(format!(
                "'{name}' replaces or implements something that others may call"
            ));
        }
        Ok(())
    }

    /// Tells whether it overrides or implements something. Whoever calls the original one gets this,
    /// without the server mentioning it. `code` has the lines of the file without comments.
    pub(crate) fn is_replacement<T: AsRef<str>>(&self, code: &[T], language: Language) -> bool {
        let name_line = (self.symbol.name_line as usize).min(code.len());
        let first = name_line.saturating_sub(MAX_ANNOTATION_LINES);
        let above = code[first..name_line].iter().rev();
        let is_annotated = language == Language::Java
            && above
                .map(|line| line.as_ref().trim())
                .enumerate()
                .take_while(|(at, line)| *at == 0 || !line.ends_with([';', '}', '{']))
                .any(|(_, line)| line.contains("@Override"));
        let own = code[name_line.saturating_sub(1)..].iter();
        let own: Vec<&str> = own.take(MAX_ANNOTATION_LINES).map(AsRef::as_ref).collect();
        let own = own.join("\n");
        let head = own.split(['{', ';']).next().unwrap_or_default();
        let in_trait = language == Language::Rust
            && self
                .around
                .last()
                .is_some_and(|around| around.name.contains(" for "));
        is_annotated || contains_word(head, "override") || in_trait
    }

    /// Returns the first and last line, with the comments, decorators and attributes that belong to
    /// it.
    pub(crate) fn lines(&self, text: &str, language: Language) -> (u32, u32) {
        let code = mask_non_code(text, language);
        let code: Vec<&str> = code.lines().collect();
        let lines: Vec<&str> = text.lines().collect();
        let first = attached_above(&lines, &code, self.symbol.start_line as usize - 1, language);
        let first = u32::try_from(first + 1).unwrap_or(self.symbol.start_line);
        (first, self.symbol.end_line)
    }
}

/// Returns the index of the first line of what is attached to the definition that starts at `start`.
/// `code` has the same lines without comments and strings.
fn attached_above(lines: &[&str], code: &[&str], start: usize, language: Language) -> usize {
    let is_comment = |at: usize| {
        let line = lines[at].trim_start();
        let is_line = if language == Language::Python {
            line.starts_with('#')
        } else {
            !line.is_empty() && !line.starts_with("//!")
        };
        is_line && code[at].trim().is_empty()
    };
    let is_mark = |line: &str| {
        let line = line.trim_start();
        ["@", "#[", "[[", "template"]
            .iter()
            .any(|mark| line.starts_with(mark))
    };
    let depth = |at: usize| {
        let count = |signs: [char; 2]| code[at].matches(signs).count();
        count([')', ']']).cast_signed() - count(['(', '[']).cast_signed()
    };
    let mut first = start.min(lines.len());
    let mut kept = first;
    while first > 0 {
        let mut at = first - 1;
        if at >= code.len() {
            break;
        }
        if !is_comment(at) {
            // An argument list may take several lines.
            let mut open = depth(at);
            while open > 0 && at > 0 {
                at -= 1;
                open += depth(at);
            }
            if open != 0 || !is_mark(code[at]) {
                break;
            }
            kept = at;
        }
        first = at;
        // A comment on top of the file is about the file.
        if first > 0 {
            kept = first;
        }
    }
    kept
}

/// Returns the changes that remove the lines in `places`, which are 1-based and inclusive.
fn without(places: &[(PathBuf, (u32, u32))]) -> Result<Edits> {
    let mut edits = Edits::default();
    let mut files: Vec<&PathBuf> = places.iter().map(|(path, _)| path).collect();
    files.sort();
    files.dedup();
    for file in files {
        let own = places.iter().filter(|(path, _)| path == file);
        let ranges: Vec<(usize, usize)> = own
            .map(|(_, (start, end))| (*start as usize - 1, *end as usize))
            .collect();
        let text = read_source_text(file)?;
        let mut new = without_lines(&text, &ranges);
        if Language::from_path(file).is_ok_and(|language| language == Language::Go) {
            new = without_unused_go_imports(&text, &new);
        }
        edits.files.push(FileChange {
            path: file.clone(),
            old: read_file(file, MAX_FILE_BYTES)?,
            new: new.into_bytes(),
            places: ranges.len(),
        });
    }
    Ok(edits)
}

/// Removes the imports from `new` that only what was deleted from `old` needed. They are errors in
/// Go.
fn without_unused_go_imports(old: &str, new: &str) -> String {
    let uses = |text: &str, package: &str| {
        let code = mask_non_code(text, Language::Go);
        let mut places = find_word(&code, package);
        places.any(|at| code[at + package.len()..].starts_with('.'))
    };
    let lines: Vec<&str> = new.lines().collect();
    let mut unused = Vec::new();
    let mut block: Option<usize> = None;
    for (at, line) in lines.iter().enumerate() {
        let line = line.trim();
        let import = if block.is_some() {
            Some(line)
        } else {
            line.strip_prefix("import ").map(str::trim_start)
        };
        let Some(import) = import else {
            continue;
        };
        if import.starts_with('(') {
            block = Some(at);
            continue;
        }
        if import.starts_with(')') {
            // Nothing may be left of the block.
            let start = block.take().unwrap_or(at);
            if start + 1 < at && (start + 1..at).all(|at| unused.contains(&(at, at + 1))) {
                unused.push((start, at + 1));
            }
            continue;
        }
        let mut parts = import.split('"');
        let alias = parts.next().unwrap_or_default().trim();
        let path = parts.next().unwrap_or_default();
        // `example.com/price/v2` normally is `price`.
        let is_version = |part: &&str| {
            let digits = part.strip_prefix('v').unwrap_or_default();
            !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit())
        };
        let name = path.rsplit('/').find(|part| !is_version(part));
        let name = if alias.is_empty() {
            name.unwrap_or_default()
        } else {
            alias
        };
        if !name.is_empty() && uses(old, name) && !uses(new, name) {
            unused.push((at, at + 1));
        }
    }
    without_lines(new, &unused)
}

/// Removes ranges of lines, and the blank lines that would otherwise double.
fn without_lines(text: &str, ranges: &[(usize, usize)]) -> String {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let mut keep = vec![true; lines.len()];
    let is_blank = |at: usize| lines[at].trim().is_empty();
    for (start, end) in ranges {
        let end = (*end).min(lines.len());
        for kept in keep.iter_mut().take(end).skip(*start) {
            *kept = false;
        }
        let before = (0..*start).rev().find(|at| keep[*at]);
        let after = (end..lines.len()).find(|at| keep[*at] && !is_blank(*at));
        let closes = after.is_none_or(|at| {
            let line = lines[at].trim_start();
            line.starts_with(['}', ')', ']'])
        });
        if closes {
            // Nothing follows that a blank line could separate.
            let blank = (0..*start)
                .rev()
                .take_while(|at| !keep[*at] || is_blank(*at));
            for at in blank.collect::<Vec<_>>() {
                keep[at] = false;
            }
        }
        if closes || before.is_none_or(|at| is_blank(at) || lines[at].trim_end().ends_with('{')) {
            keep[end..after.unwrap_or(lines.len())].fill(false);
        }
    }
    let kept = lines.iter().zip(keep).filter(|(_, keep)| *keep);
    kept.map(|(line, _)| *line).collect()
}

/// Formats the report. Its last line says what happened, and how far that was checked.
pub fn format_delete_text(summary: &DeleteSummary) -> String {
    let name = format!("{} {}", summary.kind, summary.symbol);
    let places = summary.places.join(", ");
    let mut lines = Vec::new();
    if !summary.used_by.is_empty() {
        let count = summary.used_by.len();
        let noun = if count == 1 { "place" } else { "places" };
        lines.push(format!(
            "Not deleted: {name} is still used in {count} {noun}:"
        ));
        let users = summary.used_by.iter().map(|user| format!("  {user}"));
        push_limited(&mut lines, users.collect());
        lines.push("[status: still used, nothing was changed]".to_string());
        return lines.join("\n");
    }
    if summary.outcome == ChangeOutcome::Undone {
        let count = summary.new_errors.len();
        let noun = if count == 1 { "error" } else { "errors" };
        lines.push(format!(
            "Not deleted: without {name}, there would be {count} new {noun}, so all files are as \
             before."
        ));
        push_obstacles(&mut lines, &summary.new_errors, &[], &summary.not_restored);
        lines.push("[status: undone]".to_string());
        return lines.join("\n");
    }
    let verb = match summary.outcome {
        ChangeOutcome::Planned => "Would delete",
        _ => "Deleted",
    };
    lines.push(format!("{verb} {name}, which nothing uses: {places}"));
    if !summary.now_unused.is_empty() {
        lines.push("Nothing uses this any more either:".to_string());
        let cwd = std::env::current_dir().ok();
        let items = summary.now_unused.iter();
        let items = items.map(|item| format_diagnostic_line(item, cwd.as_deref()));
        push_limited(&mut lines, items.collect());
    }
    if !summary.mentions.is_empty() {
        let listed = describe_list(&summary.mentions);
        lines.push(format!(
            "The name is still in comments, strings or other files: {listed}"
        ));
    }
    let reason = summary.reason.as_deref();
    lines.push(describe_check(
        "deleted",
        summary.status,
        reason,
        summary.files_checked,
    ));
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn symbol(
        name: &str,
        kind: &str,
        lines: (u32, u32),
        children: Vec<OutlineSymbol>,
    ) -> OutlineSymbol {
        OutlineSymbol {
            name: name.to_string(),
            kind: kind.to_string(),
            detail: None,
            start_line: lines.0,
            end_line: lines.1,
            name_line: lines.0,
            children,
        }
    }

    fn check(symbols: &[OutlineSymbol], line: u32, text: &str, language: Language) -> String {
        let name = symbols.iter().find_map(|top| {
            let mut found = None;
            top.walk(&mut Vec::new(), &mut |symbol, _| {
                if symbol.name_line == line {
                    found = Some(symbol.bare_name().to_string());
                }
            });
            found
        });
        let found = Definition::find(symbols, &name.unwrap(), line).unwrap();
        found.check(text, language).err().unwrap_or_default()
    }

    #[test]
    fn lines_are_removed_without_leaving_gaps() {
        let text = "a\n\nb\n\nc\n";
        assert_eq!(without_lines(text, &[(2, 3)]), "a\n\nc\n");
        assert_eq!(without_lines(text, &[(0, 1)]), "b\n\nc\n");
        assert_eq!(without_lines(text, &[(4, 5)]), "a\n\nb\n");
        assert_eq!(without_lines(text, &[(0, 1), (4, 5)]), "b\n");
        assert_eq!(without_lines("a\nb\nc", &[(1, 2)]), "a\nc");
        let class = "class A {\r\n  a() {}\r\n\r\n  b() {}\r\n}\r\n";
        assert_eq!(
            without_lines(class, &[(1, 2)]),
            "class A {\r\n  b() {}\r\n}\r\n"
        );
        assert_eq!(
            without_lines(class, &[(3, 4)]),
            "class A {\r\n  a() {}\r\n}\r\n"
        );
        // Two blank lines, as usual in Python.
        assert_eq!(without_lines("a\n\n\nb\n\n\nc\n", &[(3, 4)]), "a\n\n\nc\n");
    }

    #[test]
    fn comments_and_decorators_go_along() {
        let above = |text: &str, language| {
            let code = mask_non_code(text, language);
            let lines: Vec<&str> = text.lines().collect();
            let code: Vec<&str> = code.lines().collect();
            attached_above(&lines, &code, lines.len() - 1, language)
        };
        assert_eq!(
            above(
                "a();\n\n/**\n * Text.\n */\n@dec\nfoo() {}",
                Language::TypeScript
            ),
            2
        );
        assert_eq!(
            above(
                "x = 1\n@dec(\n    1,\n)\n# text\ndef f(): pass",
                Language::Python
            ),
            1
        );
        assert_eq!(above("a(\n  1)\n// text\nint f();", Language::Cpp), 2);
        assert_eq!(above("// License\nint f();", Language::Cpp), 1);
        assert_eq!(
            above("\"\"\"Text.\"\"\"\ndef f(): pass", Language::Python),
            1
        );
        assert_eq!(above("int f();", Language::Cpp), 0);
    }

    #[test]
    fn only_whole_definitions_can_be_deleted() {
        let text = "const a = 1, b = 2;\nclass C { f() {} }\nconst d = run();\nconst e = () => run();\nfn(a,\n  function g() {});\n";
        let symbols = [
            symbol("a", "const", (1, 1), Vec::new()),
            symbol("b", "const", (1, 1), Vec::new()),
            symbol(
                "C",
                "class",
                (2, 2),
                vec![symbol("f", "method", (2, 2), Vec::new())],
            ),
            symbol("d", "const", (3, 3), Vec::new()),
            symbol("e", "const", (4, 4), Vec::new()),
            symbol("g", "fn", (6, 6), Vec::new()),
        ];
        let reason = |line| check(&symbols, line, text, Language::TypeScript);
        assert!(reason(1).contains("shares its lines with 'b'"));
        assert!(reason(2).contains("shares its lines"), "{}", reason(2));
        assert!(reason(3).contains("code runs"));
        assert_eq!(reason(4), "");
        assert!(reason(6).contains("part of a statement"));

        let text = "class A {\n  @Override\n  void f() {}\n}\n";
        let class = symbol(
            "A",
            "class",
            (1, 4),
            vec![symbol("f()", "method", (3, 3), Vec::new())],
        );
        assert!(check(&[class], 3, text, Language::Java).contains("others may call"));
        let text = "impl Drop for A {\n    fn drop(&mut self) {}\n}\n";
        let methods = vec![symbol("drop", "method", (2, 2), Vec::new())];
        let block = symbol("impl Drop for A", "object", (1, 3), methods);
        assert!(check(&[block], 2, text, Language::Rust).contains("others may call"));
    }

    #[test]
    fn declarations_in_c_have_the_same_qualified_name() {
        let header = [symbol(
            "shop",
            "namespace",
            (1, 5),
            vec![symbol(
                "Cart",
                "class",
                (2, 4),
                vec![symbol("total", "method", (3, 3), Vec::new())],
            )],
        )];
        let source = [symbol(
            "shop",
            "namespace",
            (1, 3),
            vec![symbol("Cart::total", "method", (2, 2), Vec::new())],
        )];
        let name = |symbols: &[OutlineSymbol], line| {
            Definition::find(symbols, "total", line)
                .unwrap()
                .qualified_name()
        };
        assert_eq!(name(&header, 3), "shop::Cart::total");
        assert_eq!(name(&source, 2), "shop::Cart::total");
    }

    #[test]
    fn imports_of_go_go_along() {
        let head = "package a\n\nimport (\n\t\"fmt\"\n\tm \"x/math\"\n)\n\n";
        let used = "func a() { m.A() }\n";
        let old = format!("{head}{used}func b() {{ fmt.Println(m.B) }}\n");
        let new = without_unused_go_imports(&old, &format!("{head}{used}"));
        assert_eq!(new, format!("{}{used}", head.replace("\t\"fmt\"\n", "")));
        let new = without_unused_go_imports(&old, head);
        assert_eq!(new, "package a\n");
        let single = "import \"x/price/v2\"\n\nvar a = 1\n";
        let old = format!("{single}var b = price.B\n");
        assert_eq!(without_unused_go_imports(&old, single), "var a = 1\n");
        assert_eq!(without_unused_go_imports(single, single), single);
    }

    #[test]
    fn unused_things_are_told_from_errors() {
        let is_unused = |message: &str| {
            let start = json!({ "line": 0, "character": 0 });
            let item = json!({ "range": { "start": start, "end": start }, "message": message });
            is_about_unused(&DiagnosticItem::from_lsp_value(String::new(), &item).unwrap())
        };
        assert!(is_unused("\"fmt\" imported and not used"));
        assert!(is_unused("function `helper` is never used"));
        assert!(is_unused("'a' is declared but its value is never read."));
        assert!(!is_unused("Cannot find name 'a'."));
    }
}
