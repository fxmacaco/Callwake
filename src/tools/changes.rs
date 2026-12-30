//! Asks git which files and lines were changed since a commit.
//!
//! The settings of a repository can make git run programs. None of them run here, whether the user
//! trusts the project or not: git only reads, and does so without external diffs, text conversions,
//! hooks, a file system monitor and the filters that the repository itself defines.

use std::collections::BTreeMap;
use std::io::{Error, ErrorKind};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::time::timeout;

use crate::daemon::logger::{default_log_dir, FileLogger};
use crate::daemon::registry::{load_user_config, tool_command, SearchPath};
use crate::daemon::root::{confine_path_to_workspace, detect_git_worktree, Language};
use crate::error::{CallwakeError, Result};
use crate::ipc::processes::ProcessTree;
use crate::lsp::uri::display_path;

/// Time for a single command, which only reads local files.
const GIT_LIMIT: Duration = Duration::from_secs(20);

/// Largest answer of git that is read. A larger change cannot be reviewed anyway.
const MAX_GIT_OUTPUT: u64 = 32 * 1024 * 1024;

/// The tree without any files, which a repository without commits is compared with.
const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// What was changed since a commit, including files that git does not know yet.
#[derive(Debug, Default)]
pub struct Changes {
    /// Root of the repository.
    pub root: PathBuf,
    /// Ordered by path.
    pub files: Vec<ChangedFile>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileState {
    Added,
    Modified,
    Deleted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedFile {
    pub path: PathBuf,
    pub state: FileState,
    pub hunks: Vec<Hunk>,
    /// The lines that are gone.
    pub removed: String,
}

/// Lines that took the place of others.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hunk {
    /// 1-based line in the new file. If there are no new lines, the one before the change.
    pub start: u32,
    pub added: u32,
    pub removed: u32,
}

impl Hunk {
    /// Returns true if one of the lines from `start` to `end` was changed, or some were removed
    /// between them.
    pub fn touches(&self, start: u32, end: u32) -> bool {
        if self.added == 0 {
            start <= self.start && self.start < end
        } else {
            self.start <= end && start < self.start + self.added
        }
    }
}

/// Returns what was changed below `path` since the commit `base`. Everything has to be within
/// `workspace_root`.
pub async fn changes_since(base: &str, path: &Path, workspace_root: &Path) -> Result<Changes> {
    let dir = if path.is_dir() {
        path
    } else {
        path.parent().unwrap_or(path)
    };
    let git = Git::open(dir, workspace_root).await?;
    let base = git.commit(base).await?;
    let below = path.strip_prefix(&git.root).unwrap_or(Path::new(""));
    let below = match below.to_string_lossy().replace('\\', "/") {
        below if below.is_empty() => ".".to_string(),
        // Not a pattern.
        below => format!(":(literal){below}"),
    };
    let diff = [
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        "--no-renames",
        "--ignore-submodules=all",
        "--unified=0",
        "--inter-hunk-context=0",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        &base,
        "--",
        &below,
    ];
    let others = [
        "ls-files",
        "-z",
        "--others",
        "--exclude-standard",
        "--",
        &below,
    ];
    let (diff, others) = tokio::try_join!(git.run(&diff), git.run(&others))?;

    let mut files = parse_diff(&String::from_utf8_lossy(&diff));
    for name in others
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
    {
        let name = String::from_utf8_lossy(name).into_owned();
        files.entry(name).or_insert_with(|| ChangedFile {
            path: PathBuf::new(),
            state: FileState::Added,
            hunks: vec![Hunk {
                start: 1,
                added: u32::MAX - 1,
                removed: 0,
            }],
            removed: String::new(),
        });
    }
    let files = files.into_iter().filter_map(|(name, file)| {
        let path = git
            .root
            .join(name.replace('/', std::path::MAIN_SEPARATOR_STR));
        let path = match file.state {
            FileState::Deleted => path,
            // Links may lead anywhere.
            _ => confine_path_to_workspace(&path, workspace_root).ok()?,
        };
        Some(ChangedFile { path, ..file })
    });
    let files = files.collect();
    Ok(Changes {
        root: git.root,
        files,
    })
}

/// A repository, and how to ask git about it.
struct Git {
    root: PathBuf,
    program: std::process::Command,
    /// Settings that keep it from running programs.
    settings: Vec<String>,
}

impl Git {
    async fn open(dir: &Path, workspace_root: &Path) -> Result<Self> {
        let no_repository = || {
            let message = format!("{} is not in a git repository", dir.display());
            CallwakeError::Protocol(message)
        };
        let root = detect_git_worktree(dir)
            .map(|found| found.worktree_root)
            .filter(|root| root.starts_with(workspace_root))
            .ok_or_else(no_repository)?;
        let global = load_user_config()?;
        let search = SearchPath::from_env(None);
        let program = tool_command("git", Language::C, &root, &global, &search)
            .ok_or_else(|| CallwakeError::Protocol("git is not installed".to_string()))?;
        let mut git = Self {
            root,
            program,
            settings: Vec::new(),
        };
        git.settings = git.without_filters().await?;

        // The settings can name any other directory.
        let top = git.run(&["rev-parse", "--show-toplevel"]).await?;
        let top = PathBuf::from(String::from_utf8_lossy(&top).trim_end());
        let is_same = std::fs::canonicalize(top).is_ok_and(|top| top == git.root);
        if is_same {
            Ok(git)
        } else {
            Err(CallwakeError::SecurityPolicy(format!(
                "the files of the repository in {} are somewhere else",
                git.root.display()
            )))
        }
    }

    /// Returns settings that switch off the filters which the repository defines. Those of the user,
    /// for example for large files, are as trustworthy as git itself.
    async fn without_filters(&self) -> Result<Vec<String>> {
        let args = [
            "config",
            "-z",
            "--show-scope",
            "--name-only",
            "--get-regexp",
            "^filter\\.",
        ];
        let found = self.output(&args).await?.1;
        let found = String::from_utf8_lossy(&found);
        let mut settings = Vec::new();
        let mut parts = found.split('\0');
        while let (Some(scope), Some(name)) = (parts.next(), parts.next()) {
            if matches!(scope, "system" | "global") {
                continue;
            }
            // There would be no telling where the name ends.
            if name.contains('=') {
                return Err(CallwakeError::SecurityPolicy(format!(
                    "the repository has a filter with a strange name: {name}"
                )));
            }
            let value = if name.ends_with(".required") {
                "false"
            } else {
                ""
            };
            settings.push(format!("{name}={value}"));
        }
        Ok(settings)
    }

    /// Returns the id of the commit that `name` stands for.
    async fn commit(&self, name: &str) -> Result<String> {
        let commit = format!("{name}^{{commit}}");
        let args = [
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &commit,
        ];
        let (success, id) = self.output(&args).await?;
        let id = String::from_utf8_lossy(&id).trim().to_string();
        let is_id = id.len() >= 40 && id.chars().all(|c| c.is_ascii_hexdigit());
        match name {
            _ if success && is_id => Ok(id),
            "HEAD" => Ok(EMPTY_TREE.to_string()),
            _ => Err(CallwakeError::Protocol(format!(
                "there is no commit '{name}'"
            ))),
        }
    }

    /// Returns what git prints. It is an error if it fails.
    async fn run(&self, args: &[&str]) -> Result<Vec<u8>> {
        match self.output(args).await? {
            (true, output) => Ok(output),
            (false, _) => Err(CallwakeError::Protocol(format!(
                "git {} failed in {}",
                args[0],
                self.root.display()
            ))),
        }
    }

    /// Returns whether git succeeded, and what it printed.
    async fn output(&self, args: &[&str]) -> Result<(bool, Vec<u8>)> {
        let mut command = Command::new(self.program.get_program());
        command.env_clear();
        for (name, value) in self.program.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("LC_ALL", "C")
            .current_dir(display_path(&self.root))
            .arg("--no-pager");
        let fixed = [
            "core.fsmonitor=false",
            "core.hooksPath=/dev/null",
            "core.quotePath=false",
        ];
        for setting in fixed
            .into_iter()
            .chain(self.settings.iter().map(String::as_str))
        {
            command.args(["-c", setting]);
        }
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let logger = FileLogger::new(default_log_dir());
        let (mut child, tree) = ProcessTree::spawn(&mut command, &logger)?;
        let stdout = child.stdout.take();
        let result = timeout(GIT_LIMIT, async {
            let output = read_limited(stdout).await?;
            Ok::<_, Error>((child.wait().await?.success(), output))
        })
        .await;
        tree.end().await;
        match result {
            Ok(result) => Ok(result?),
            Err(_) => Err(CallwakeError::Timeout(format!(
                "git {} took more than {} s",
                args[0],
                GIT_LIMIT.as_secs()
            ))),
        }
    }
}

async fn read_limited(stream: Option<impl AsyncRead + Unpin>) -> std::io::Result<Vec<u8>> {
    let mut output = Vec::new();
    if let Some(stream) = stream {
        let mut stream = stream.take(MAX_GIT_OUTPUT + 1);
        stream.read_to_end(&mut output).await?;
    }
    if output.len() as u64 > MAX_GIT_OUTPUT {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "the change is too large",
        ));
    }
    Ok(output)
}

/// Reads a diff without context into files by their path, which is still missing in them.
fn parse_diff(diff: &str) -> BTreeMap<String, ChangedFile> {
    let mut files = BTreeMap::new();
    let mut current: Option<(String, ChangedFile)> = None;
    // Lines left in the hunk. They may look like anything else.
    let (mut old, mut new) = (0, 0);
    for line in diff.split('\n') {
        if old > 0 && line.starts_with('-') {
            old -= 1;
            if let Some((_, file)) = &mut current {
                file.removed.push_str(&line[1..]);
                file.removed.push('\n');
            }
        } else if new > 0 && line.starts_with('+') {
            new -= 1;
        } else if let Some(header) = line.strip_prefix("diff --git ") {
            files.extend(current.take());
            let file = ChangedFile {
                path: PathBuf::new(),
                state: FileState::Modified,
                hunks: Vec::new(),
                removed: String::new(),
            };
            // The same path twice, which is all there is for a file without lines.
            let half = header.len() / 2;
            let name = header.get(half + 1..).unwrap_or_default();
            current = Some((path_in_diff(name), file));
        } else if let Some((name, file)) = &mut current {
            if line.starts_with("new file mode") {
                file.state = FileState::Added;
            } else if line.starts_with("deleted file mode") {
                file.state = FileState::Deleted;
            } else if let Some(path) = line.strip_prefix("+++ ").or(line.strip_prefix("--- ")) {
                // Git ends a path with a tab if there are spaces in it.
                let path = path.trim_end_matches(['\t', '\r']);
                if path != "/dev/null" {
                    *name = path_in_diff(path);
                }
            } else if let Some(hunk) = line.strip_prefix("@@ ").and_then(parse_hunk) {
                (old, new) = (hunk.removed, hunk.added);
                file.hunks.push(hunk);
            }
        }
    }
    files.extend(current);
    files
}

/// Reads `-3,2 +3 @@`.
fn parse_hunk(header: &str) -> Option<Hunk> {
    let mut parts = header.split(' ');
    let range = |part: Option<&str>, sign: char| {
        let part = part?.strip_prefix(sign)?;
        let (start, count) = part.split_once(',').unwrap_or((part, "1"));
        Some((start.parse::<u32>().ok()?, count.parse::<u32>().ok()?))
    };
    let (_, removed) = range(parts.next(), '-')?;
    let (start, added) = range(parts.next(), '+')?;
    Some(Hunk {
        start,
        added,
        removed,
    })
}

/// Removes the prefix of a path in a diff, and the quotes that it has if there are special characters
/// in it.
fn path_in_diff(path: &str) -> String {
    let unquoted = path
        .strip_prefix('"')
        .and_then(|path| path.strip_suffix('"'));
    let path = unquoted.map_or_else(|| path.to_string(), unescape);
    let path = path.strip_prefix("a/").or(path.strip_prefix("b/"));
    path.unwrap_or_default().to_string()
}

/// Resolves the escapes of a string in C.
fn unescape(text: &str) -> String {
    let mut bytes = Vec::new();
    let mut rest = text.as_bytes();
    while let Some((&byte, after)) = rest.split_first() {
        rest = after;
        if byte != b'\\' {
            bytes.push(byte);
            continue;
        }
        let octal = rest
            .get(..3)
            .and_then(|digits| std::str::from_utf8(digits).ok());
        if let Some(byte) = octal.and_then(|digits| u8::from_str_radix(digits, 8).ok()) {
            bytes.push(byte);
            rest = &rest[3..];
            continue;
        }
        let Some((&byte, after)) = rest.split_first() else {
            break;
        };
        rest = after;
        bytes.push(match byte {
            b'n' => b'\n',
            b't' => b'\t',
            b'r' => b'\r',
            other => other,
        });
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// Runs git like the user would, with nothing but the settings of the repository.
    fn git(dir: &Path, args: &[&str]) {
        let output = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(["-c", "core.autocrlf=false", "-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(display_path(dir))
            .output()
            .unwrap();
        let message = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(output.status.success(), "{args:?}: {message}");
    }

    fn repository() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        git(&root, &["init", "-q"]);
        (tmp, root)
    }

    #[tokio::test]
    async fn changed_lines_are_found() {
        let (_tmp, root) = repository();
        fs::create_dir(root.join("sub")).unwrap();
        fs::write(root.join("a.py"), "a\nb\nc\nd\n").unwrap();
        fs::write(root.join("sub/gone.py"), "--- x\n+++ y\n").unwrap();
        // Everything is new as long as there is no commit.
        let all = changes_since("HEAD", &root, &root).await.unwrap();
        assert!(all.files.iter().all(|file| file.state == FileState::Added));
        assert_eq!(all.files.len(), 2);

        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "first"]);
        assert!(changes_since("HEAD", &root, &root)
            .await
            .unwrap()
            .files
            .is_empty());

        fs::write(root.join("a.py"), "a\nB\nB\nc\n").unwrap();
        fs::remove_file(root.join("sub/gone.py")).unwrap();
        fs::write(root.join("sub/new \u{e9}.py"), "x\n").unwrap();
        fs::write(root.join("sub/staged.py"), "x\ny\n").unwrap();
        git(&root, &["add", "sub/staged.py"]);
        let found = changes_since("HEAD", &root, &root).await.unwrap();
        assert_eq!(found.root, root);
        let names: Vec<_> = found
            .files
            .iter()
            .map(|file| (&file.path, file.state))
            .collect();
        assert_eq!(
            names,
            [
                (&root.join("a.py"), FileState::Modified),
                (&root.join("sub").join("gone.py"), FileState::Deleted),
                (&root.join("sub").join("new \u{e9}.py"), FileState::Added),
                (&root.join("sub").join("staged.py"), FileState::Added),
            ]
        );
        let (changed, gone) = (&found.files[0], &found.files[1]);
        assert_eq!(changed.removed, "b\nd\n");
        assert_eq!(
            changed.hunks,
            [
                Hunk {
                    start: 2,
                    added: 2,
                    removed: 1
                },
                Hunk {
                    start: 4,
                    added: 0,
                    removed: 1
                },
            ]
        );
        assert_eq!(gone.removed, "--- x\n+++ y\n");
        assert_eq!(
            found.files[3].hunks,
            [Hunk {
                start: 1,
                added: 2,
                removed: 0
            }]
        );

        let below = changes_since("HEAD", &root.join("sub"), &root)
            .await
            .unwrap();
        assert_eq!(below.files.len(), 3);
        let missing = changes_since("--output=x", &root, &root).await;
        assert!(missing.is_err() && !root.join("x").exists());
    }

    #[tokio::test]
    async fn repositories_cannot_make_git_run_programs() {
        let (_tmp, root) = repository();
        fs::write(root.join("a.py"), "a\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "first"]);

        // Git starts all of these with a shell, also on Windows.
        let marker = root.join(".git").join("marker");
        let trap = format!("touch '{}'", display_path(&marker).replace('\\', "/"));
        fs::write(root.join(".gitattributes"), "*.py filter=trap diff=trap\n").unwrap();
        for (name, value) in [
            ("core.fsmonitor", trap.clone()),
            ("diff.external", trap.clone()),
            ("diff.trap.textconv", format!("{trap}; cat")),
            ("diff.trap.command", trap.clone()),
            ("filter.trap.clean", format!("{trap}; cat")),
            ("filter.trap.smudge", "cat".to_string()),
            ("filter.trap.required", "true".to_string()),
        ] {
            git(&root, &["config", name, &value]);
        }
        fs::write(root.join("a.py"), "b\n").unwrap();

        let found = changes_since("HEAD", &root, &root).await.unwrap();
        assert_eq!(found.files.len(), 2);
        assert_eq!(found.files[1].removed, "a\n");
        assert!(!marker.exists());
        // They do work.
        git(&root, &["diff", "HEAD"]);
        assert!(marker.exists());

        git(&root, &["config", "core.worktree", "../elsewhere"]);
        assert!(changes_since("HEAD", &root, &root).await.is_err());
    }

    #[test]
    fn paths_with_special_characters_are_read() {
        let diff = "\
diff --git \"a/a\\tb.py\" \"b/a\\tb.py\"
new file mode 100644
index 0000000..e69de29
diff --git a/with space.py b/with space.py
--- a/with space.py\t
+++ b/with space.py\t
@@ -1 +1 @@ def a():
-a
+b
\\ No newline at end of file
";
        let files = parse_diff(diff);
        let names: Vec<&str> = files.keys().map(String::as_str).collect();
        assert_eq!(names, ["a\tb.py", "with space.py"]);
        assert_eq!(files["with space.py"].removed, "a\n");
        assert_eq!(unescape(r#"\303\251\"\\"#), "\u{e9}\"\\");
    }

    #[test]
    fn hunks_touch_what_they_change() {
        let changed = Hunk {
            start: 5,
            added: 2,
            removed: 0,
        };
        for (start, end, expected) in [(1, 4, false), (1, 5, true), (6, 9, true), (7, 9, false)] {
            assert_eq!(changed.touches(start, end), expected);
        }
        // Between the lines 5 and 6.
        let removed = Hunk {
            start: 5,
            added: 0,
            removed: 3,
        };
        for (start, end, expected) in [(1, 5, false), (5, 6, true), (6, 9, false)] {
            assert_eq!(removed.touches(start, end), expected);
        }
    }
}
