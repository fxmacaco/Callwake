//! Starts slow language servers before they are needed: when the user sends a message, instead of
//! after the first edit.
//!
//! Only Java takes that long, because its server runs a Gradle or Maven build first. The project is
//! the one that the session worked on last, the one that it was started in, or one that the message
//! names. Whether the server may start at all is up to the daemon, as for any other request.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::json;
use tokio::task::spawn_blocking;
use tokio::time::timeout;

use crate::daemon::client::PersistentConnection;
use crate::daemon::root::{resolve_workspace_root, Language};
use crate::tools::sources::find_source_file;

/// The message of the user has to wait for this.
const TIME_LIMIT: Duration = Duration::from_secs(3);

/// Each of these servers needs more than a gigabyte.
const MAX_PROJECTS: usize = 1;

/// How deep projects are looked for by their name, below a directory that contains many.
const MAX_DEPTH: usize = 2;

/// Directories looked at for that.
const MAX_DIRS: usize = 2_000;

/// Shorter names are often ordinary words.
const MIN_NAME_CHARS: usize = 4;

/// Tells whether it takes long to start the server for `file`.
pub(crate) fn starts_slowly(file: &Path) -> bool {
    matches!(Language::from_path(file), Ok(Language::Java))
}

/// Makes the daemon start a server for what `message` is probably about. `last` is the last file of a
/// slow language that was edited. Nobody has to know if this fails, since the first check then starts
/// the server.
pub(crate) async fn prepare(dirs: Vec<PathBuf>, last: Option<PathBuf>, message: String) {
    let work = async {
        let find = move || projects(&dirs, last, &message);
        for (file, root) in spawn_blocking(find).await.unwrap_or_default() {
            let params = json!({
                "file": file.display().to_string(),
                "workspace_root": root.display().to_string()
            });
            // Not through a `ToolBackend`: it would start a server in this process if there can be no
            // daemon, and end it right away.
            let connection = PersistentConnection::default();
            let _ = connection.request("lsp/warm", params, true).await;
        }
    };
    let _ = timeout(TIME_LIMIT, work).await;
}

/// Returns a file of each project to prepare, with the workspace that it is in.
fn projects(dirs: &[PathBuf], last: Option<PathBuf>, message: &str) -> Vec<(PathBuf, PathBuf)> {
    let mut roots: Vec<PathBuf> = Vec::new();
    for dir in dirs {
        if let Ok(root) = resolve_workspace_root(dir) {
            if !roots.contains(&root) {
                roots.push(root);
            }
        }
    }
    let root_of = |file: &Path| roots.iter().find(|root| file.starts_with(root)).cloned();
    let first_file = |dir: &Path| {
        let file = find_source_file(dir, starts_slowly)?;
        let root = root_of(&file)?;
        Some((file, root))
    };
    let last = last.filter(|file| file.is_file());
    let last = last.and_then(|file| Some((file.clone(), root_of(&file)?)));
    let named = || roots.iter().find_map(|root| named_project(root, message));
    let current = || {
        let mut projects = roots.iter().filter(|root| is_project(root));
        projects.find_map(|root| first_file(root))
    };
    // What the message says is more recent than what was done before.
    let named = named().and_then(|dir| first_file(&dir));
    let found = named.or(last).or_else(current);
    found.into_iter().take(MAX_PROJECTS).collect()
}

fn is_project(dir: &Path) -> bool {
    Language::Java.has_manifest(dir)
}

/// Returns the project below `root` whose directory is named in `message`. The longest name wins,
/// since others may be a part of it.
fn named_project(root: &Path, message: &str) -> Option<PathBuf> {
    let message = message.to_lowercase();
    let is_part = |c: char| c.is_alphanumeric() || matches!(c, '-' | '_');
    let words: HashSet<&str> = message.split(|c: char| !is_part(c)).collect();
    let mut level = vec![root.to_path_buf()];
    let mut left = MAX_DIRS;
    let mut best: Option<(usize, PathBuf)> = None;
    for _ in 0..MAX_DEPTH {
        let mut next = Vec::new();
        for dir in level {
            for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
                if left == 0 {
                    break;
                }
                left -= 1;
                // Links are not followed.
                if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().to_lowercase();
                let length = name.chars().count();
                let is_best = best.as_ref().is_none_or(|(best, _)| length > *best);
                if length >= MIN_NAME_CHARS
                    && is_best
                    && words.contains(name.as_str())
                    && is_project(&entry.path())
                {
                    best = Some((length, entry.path()));
                }
                if !name.starts_with('.') && name != "node_modules" {
                    next.push(entry.path());
                }
            }
        }
        level = next;
    }
    best.map(|(_, dir)| dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory with two projects in Java and one without a build, and its canonical path.
    fn workspace() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        for project in ["shop", "mods/shop-plugin"] {
            let dir = root.join(project);
            fs::create_dir_all(dir.join("src")).unwrap();
            fs::write(dir.join("build.gradle"), "").unwrap();
            fs::write(dir.join("src/App.java"), "class App {}").unwrap();
        }
        fs::create_dir_all(root.join("notes")).unwrap();
        (tmp, root)
    }

    #[test]
    fn projects_are_found_by_their_whole_name() {
        let (_tmp, root) = workspace();
        let find = |message: &str| named_project(&root, message);
        assert_eq!(find("fix the shop, please"), Some(root.join("shop")));
        assert_eq!(
            find(r"open C:\code\mods\Shop-Plugin\src"),
            Some(root.join("mods/shop-plugin"))
        );
        assert_eq!(find("go shopping and take notes"), None);
        assert_eq!(find(""), None);
    }

    #[test]
    fn the_message_counts_more_than_the_last_edit() {
        let (_tmp, root) = workspace();
        let last = root.join("shop/src/App.java");
        let dirs = [root.join("mods"), root.clone()];
        let find = |last: Option<&PathBuf>, message: &str| {
            let found = projects(&dirs, last.cloned(), message);
            found.into_iter().map(|(file, _)| file).next()
        };
        let plugin = root.join("mods/shop-plugin/src/App.java");
        assert_eq!(find(Some(&last), "look at shop-plugin"), Some(plugin));
        assert_eq!(find(Some(&last), "go on"), Some(last.clone()));
        assert_eq!(find(Some(&root.join("gone.java")), "go on"), None);
        assert_eq!(find(None, "go on"), None);
        // Started in a project.
        let inside = projects(&[root.join("shop")], None, "go on");
        assert_eq!(inside, [(last, root.join("shop"))]);
    }
}
