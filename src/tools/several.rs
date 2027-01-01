//! Lets one call ask for several names or files, so that an agent does not need a turn for each.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;
use serde_json::{json, Value};
use tokio::time::Instant;

use crate::error::{CallwakeError, Result};
use crate::tools::context::{execute_context, format_context_text, ContextSummary};
use crate::tools::find::{execute_find, format_find_text, FindSummary};
use crate::tools::outline::{execute_outline, format_outline_text, OutlineSummary};
use crate::tools::{ask_for_all, confine_to_current_workspace, ToolBackend};

/// A longer list is an error, so that nothing is left out silently.
const MAX_ITEMS: usize = 20;

/// Lines of code that several names share, if that is less than what each of them may have.
const SHARED_LINES: usize = 240;

/// Every request has a limit of its own, which comes first.
const TIME_LIMIT: Duration = Duration::from_secs(600);

/// Splits lists at commas, except for those in brackets, as in `total(int, int)`.
pub fn split_list<S: AsRef<str>>(lists: impl IntoIterator<Item = S>) -> Vec<String> {
    let mut items: Vec<String> = Vec::new();
    for list in lists {
        let mut depth = 0_i32;
        let is_separator = |c: char| {
            match c {
                '(' | '[' | '<' | '{' => depth += 1,
                ')' | ']' | '>' | '}' => depth -= 1,
                _ => {}
            }
            c == ',' && depth <= 0
        };
        let parts = list.as_ref().split(is_separator).map(str::trim);
        for part in parts.filter(|part| !part.is_empty()) {
            if !items.iter().any(|item| item == part) {
                items.push(part.to_string());
            }
        }
    }
    items
}

/// Splits lists of paths like [`split_list`], unless there is a file with a comma in its name.
pub fn split_paths<S: AsRef<str>>(lists: impl IntoIterator<Item = S>) -> Vec<PathBuf> {
    // Does not look at anything outside of the workspace.
    split_paths_with(lists, |path| confine_to_current_workspace(path).is_ok())
}

fn split_paths_with<S: AsRef<str>>(
    lists: impl IntoIterator<Item = S>,
    exists: impl Fn(&Path) -> bool,
) -> Vec<PathBuf> {
    let paths = lists.into_iter().flat_map(|list| {
        let list = list.as_ref();
        if list.contains(',') && exists(Path::new(list)) {
            vec![list.to_string()]
        } else {
            split_list([list])
        }
    });
    paths.map(PathBuf::from).collect()
}

/// What was found for each of the requested names or files.
pub struct Answers<T> {
    items: Vec<(String, Result<T>)>,
    format: fn(&T) -> String,
    is_indexing: fn(&T) -> bool,
}

impl<T: Serialize> Answers<T> {
    async fn ask<F: Future<Output = Result<T>>>(
        items: Vec<String>,
        ask: impl Fn(usize) -> F,
        format: fn(&T) -> String,
        is_indexing: fn(&T) -> bool,
    ) -> Result<Self> {
        if items.is_empty() || items.len() > MAX_ITEMS {
            let count = items.len();
            let message = format!("expected 1 to {MAX_ITEMS} names or files, and not {count}");
            return Err(CallwakeError::Protocol(message));
        }
        let answers = ask_for_all(items.len(), Instant::now() + TIME_LIMIT, ask).await;
        let missing = || Err(CallwakeError::Protocol("no answer in time".to_string()));
        let answers = answers.into_iter().map(|a| a.unwrap_or_else(missing));
        let mut items: Vec<_> = items.into_iter().zip(answers).collect();
        // A single one fails like any other call.
        if items.len() == 1 {
            let (item, answer) = items.remove(0);
            items.push((item, Ok(answer?)));
        }
        Ok(Self {
            items,
            format,
            is_indexing,
        })
    }

    /// Returns the results of those that did not fail.
    pub fn found(&self) -> impl Iterator<Item = &T> {
        let answers = self.items.iter();
        answers.filter_map(|(_, answer)| answer.as_ref().ok())
    }

    /// Tells whether at least one of them failed.
    pub fn has_failed(&self) -> bool {
        self.items.iter().any(|(_, answer)| answer.is_err())
    }

    pub fn is_indexing(&self) -> bool {
        self.found().any(self.is_indexing)
    }

    /// Formats the results for people and models.
    pub fn text(&self) -> String {
        let answers = self.items.iter().map(|(item, answer)| match answer {
            Ok(found) => (self.format)(found),
            Err(err) => format!("{item}: error: {}", err.user_message()),
        });
        answers.collect::<Vec<_>>().join("\n\n")
    }

    /// Returns an object for a single one, and else a list.
    pub fn json(&self) -> Result<String> {
        let mut values = Vec::new();
        for (item, answer) in &self.items {
            values.push(match answer {
                Ok(found) => serde_json::to_value(found)?,
                Err(err) => json!({ "requested": item, "error": err.user_message() }),
            });
        }
        let value = if values.len() == 1 {
            values.remove(0)
        } else {
            Value::Array(values)
        };
        Ok(serde_json::to_string_pretty(&value)?)
    }
}

/// Finds each of `names`. Each may have `lines` lines of code, as long as there are few of them.
pub async fn find_all(
    backend: &ToolBackend,
    names: &[String],
    path: Option<&Path>,
    lines: usize,
) -> Result<Answers<FindSummary>> {
    let lines = match names.len() {
        0 | 1 => lines,
        count => lines.min(SHARED_LINES / count),
    };
    let ask = |index: usize| execute_find(backend, &names[index], path, lines);
    Answers::ask(names.to_vec(), ask, format_find_text, |found| {
        found.indexing
    })
    .await
}

/// Describes each of `symbols`, which are in the same file.
pub async fn context_of_all(
    backend: &ToolBackend,
    file: &Path,
    symbols: &[String],
    line_hint: Option<u32>,
) -> Result<Answers<ContextSummary>> {
    let ask = |index: usize| execute_context(backend, file, &symbols[index], line_hint);
    Answers::ask(symbols.to_vec(), ask, format_context_text, |found| {
        found.indexing
    })
    .await
}

/// Lists what is in each of `files`.
pub async fn outline_all(
    backend: &ToolBackend,
    files: &[PathBuf],
) -> Result<Answers<OutlineSummary>> {
    let names = files.iter().map(|file| file.display().to_string());
    let ask = |index: usize| execute_outline(backend, &files[index]);
    Answers::ask(names.collect(), ask, format_outline_text, |found| {
        found.indexing
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_are_split_outside_of_brackets() {
        let items = split_list(["a, Cart.total ,,b(int, Map<K, V>)", "c", "a"]);
        assert_eq!(items, ["a", "Cart.total", "b(int, Map<K, V>)", "c"]);
        assert!(split_list([" , "]).is_empty());

        let exists = |path: &Path| path == Path::new("odd,name.ts");
        let paths = split_paths_with(["odd,name.ts", "a.ts,b.ts"], exists);
        assert_eq!(paths, ["odd,name.ts", "a.ts", "b.ts"].map(PathBuf::from));
        assert_eq!(
            split_paths(["a.ts, b.ts"]),
            ["a.ts", "b.ts"].map(PathBuf::from)
        );
    }

    #[tokio::test]
    async fn one_failure_does_not_hide_the_other_answers() {
        let ask = |fails: usize| {
            move |index: usize| async move {
                if index >= fails {
                    return Err(CallwakeError::Protocol("gone".to_string()));
                }
                Ok(index)
            }
        };
        let names = |count: usize| (0..count).map(|i| format!("n{i}")).collect::<Vec<_>>();
        let format = |found: &usize| format!("found {found}");
        let answers = Answers::ask(names(2), ask(1), format, |_| false).await;
        let answers = answers.ok().unwrap();
        assert!(answers.has_failed());
        assert_eq!(answers.found().collect::<Vec<_>>(), [&0]);
        assert_eq!(answers.text(), "found 0\n\nn1: error: protocol error: gone");
        let json: Value = serde_json::from_str(&answers.json().unwrap()).unwrap();
        assert_eq!(
            json,
            json!([0, { "requested": "n1", "error": "protocol error: gone" }])
        );

        let one = Answers::ask(names(1), ask(1), format, |_| false).await;
        assert_eq!(one.ok().unwrap().json().unwrap(), "0");
        for (count, fails) in [(1, 0), (0, 0), (MAX_ITEMS + 1, 99)] {
            let answers = Answers::ask(names(count), ask(fails), format, |_| false).await;
            assert!(answers.is_err(), "{count}");
        }
    }
}
