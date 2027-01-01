use std::path::Path;

use crate::error::Result;
use crate::install::files::{apply_edit, ConfigUpdate, FileEdit};

pub use crate::install::files::ConfigAction as RulesAction;

/// Start sentinel wrapping the reversible `callwake` behavioral rules block.
pub const RULES_START_MARKER: &str = "<!-- callwake:start -->";

/// End sentinel wrapping the reversible `callwake` behavioral rules block.
pub const RULES_END_MARKER: &str = "<!-- callwake:end -->";

/// Behavioral guidance block injected when `--with-rules` is enabled.
pub fn managed_rules_block() -> String {
    format!(
        "{RULES_START_MARKER}\n\
## Code Intelligence (callwake)\n\
\n\
Prefer `callwake` MCP tools over whole-project type-checks between edits and over broad text searches:\n\
- Use `check` after edits. Only `status: complete` without errors means clean, and only for the scope it names. Otherwise repeat it, or run the project's own checker.\n\
- Use `impact` before changing a symbol, and `review` before a commit.\n\
- Use `context` to get the code and type of symbols, and `outline` before reading a large file, or with a directory for a map of the project.\n\
- Use `rename` to rename a symbol or move a file, `delete` to remove unused code, and `check` with `fix` to correct imports.\n\
- Use `tests` to run only the tests that depend on changed files.\n\
{RULES_END_MARKER}"
    )
}

/// Injects or updates the reversible `callwake` rules block inside `existing`.
pub fn inject_rules_block(existing: &str) -> (String, bool) {
    let block = managed_rules_block();

    if let (Some(start), Some(end_rel)) = (
        existing.find(RULES_START_MARKER),
        existing.find(RULES_END_MARKER),
    ) {
        if end_rel >= start {
            let end = end_rel + RULES_END_MARKER.len();
            let mut rebuilt = String::with_capacity(existing.len() + block.len());
            rebuilt.push_str(&existing[..start]);
            rebuilt.push_str(&block);
            rebuilt.push_str(&existing[end..]);
            let changed = rebuilt != existing;
            return (rebuilt, changed);
        }
    }

    if existing.trim().is_empty() {
        return (format!("{block}\n"), true);
    }

    let trimmed_end = existing.trim_end_matches(['\r', '\n']);
    let updated = format!("{trimmed_end}\n\n{block}\n");
    (updated, true)
}

/// Removes the reversible `callwake` rules block from `existing`, preserving all other content.
pub fn remove_rules_block(existing: &str) -> (String, bool) {
    let Some(start) = existing.find(RULES_START_MARKER) else {
        return (existing.to_string(), false);
    };
    let Some(end_start) = existing[start..].find(RULES_END_MARKER) else {
        return (existing.to_string(), false);
    };
    let end = start + end_start + RULES_END_MARKER.len();

    let before = existing[..start].trim_end_matches(['\r', '\n']);
    let after = existing[end..].trim_start_matches(['\r', '\n']);

    let rebuilt = match (before.is_empty(), after.is_empty()) {
        (true, true) => String::new(),
        (true, false) => format!("{after}\n"),
        (false, true) => format!("{before}\n"),
        (false, false) => format!("{before}\n\n{after}\n"),
    };

    (rebuilt, true)
}

/// Adds the rules block to a file, or removes it. See [`apply_edit`].
pub fn apply_rules_file(path: &Path, uninstall: bool, dry_run: bool) -> Result<ConfigUpdate> {
    let edit = FileEdit {
        add: |text| Ok(inject_rules_block(text)),
        remove: |text| Ok(remove_rules_block(text)),
    };
    apply_edit(path, &edit, uninstall, dry_run)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_block_inject_is_idempotent_and_cleanly_reversible() {
        let user_notes = "# Team Conventions\n\nAlways run unit tests.\n";
        let (injected, changed1) = inject_rules_block(user_notes);
        assert!(changed1);
        assert!(injected.contains(RULES_START_MARKER));
        assert!(injected.contains(RULES_END_MARKER));
        assert!(injected.contains("Always run unit tests."));

        // Second injection must be a no-op
        let (re_injected, changed2) = inject_rules_block(&injected);
        assert!(!changed2);
        assert_eq!(re_injected, injected);

        // Removal restores original user notes cleanly
        let (removed, did_remove) = remove_rules_block(&injected);
        assert!(did_remove);
        assert!(!removed.contains(RULES_START_MARKER));
        assert!(!removed.contains(RULES_END_MARKER));
        assert_eq!(removed, user_notes);
    }
}
