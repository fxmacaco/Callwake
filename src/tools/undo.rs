//! Takes back a rename, move or deletion that was made earlier, or corrected imports.
//!
//! The texts before and after each change are kept in the directory of the user for data of programs,
//! next to the statistics. Nothing is put back over something that was written since.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::task::spawn_blocking;

use crate::daemon::root::{confine_path_in_workspace, resolve_workspace_root};
use crate::error::Result;
use crate::stats::default_stats_path;
use crate::tools::edits::{
    describe_list, new_path, refused, Applied, ChangeOutcome, Edits, FileChange,
};
use crate::tools::format_path_display;

/// Changes of a project that can be taken back, one after the other.
const MAX_KEPT: usize = 10;

/// Nobody remembers older ones.
const MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Text of all changed files together, before and after. Larger changes cannot be taken back.
const MAX_BYTES: usize = 32 * 1024 * 1024;

/// A change that was made and kept.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Change {
    root: PathBuf,
    /// What was done, such as `rename a -> b`.
    label: String,
    files: Vec<ChangedText>,
    moves: Vec<(PathBuf, PathBuf)>,
    /// Directories that were created for the moves, the outermost first.
    created: Vec<PathBuf>,
}

#[derive(Debug, Serialize, Deserialize)]
struct ChangedText {
    /// Before any move.
    path: PathBuf,
    old: String,
    new: String,
}

impl Change {
    /// Returns `None` if it is too large to keep it, or not text.
    pub fn new(
        root: &Path,
        label: String,
        files: Vec<FileChange>,
        moves: Vec<(PathBuf, PathBuf)>,
        created: Vec<PathBuf>,
    ) -> Option<Self> {
        let size: usize = files.iter().map(|f| f.old.len() + f.new.len()).sum();
        if size > MAX_BYTES {
            return None;
        }
        let texts = files.into_iter().map(|file| {
            Some(ChangedText {
                path: file.path,
                old: String::from_utf8(file.old).ok()?,
                new: String::from_utf8(file.new).ok()?,
            })
        });
        Some(Self {
            root: root.to_path_buf(),
            label,
            files: texts.collect::<Option<_>>()?,
            moves,
            created,
        })
    }
}

/// What was done to take back a change.
#[derive(Debug, Clone, Serialize)]
pub struct UndoSummary {
    /// What the change was.
    pub change: String,
    pub outcome: ChangeOutcome,
    pub files: Vec<String>,
    /// Files that are back in their place, from where and to where.
    pub moved: Vec<(String, String)>,
    /// Changes before it that can be taken back as well.
    pub left: usize,
}

/// Remembers a change, which replaces the oldest one if there are too many.
pub(crate) fn record(change: &Change) {
    let dir = History::of(&default_stats_path().with_file_name("undo"), &change.root);
    // The change was made, whether it can be taken back or not.
    let _ = dir.push(change);
}

/// Forgets the changes of a project, because a later one cannot be taken back.
pub(crate) fn forget(root: &Path) {
    let dir = History::of(&default_stats_path().with_file_name("undo"), root);
    for file in dir.files() {
        let _ = fs::remove_file(file);
    }
}

/// Takes back the last change of the current project. With `dry_run`, only tells which one that is.
pub async fn execute_undo(dry_run: bool) -> Result<UndoSummary> {
    let undo = move || {
        let cwd = std::env::current_dir()?;
        let root = resolve_workspace_root(&cwd)?;
        let history = History::of(&default_stats_path().with_file_name("undo"), &root);
        history.undo(&root, &cwd, dry_run)
    };
    spawn_blocking(undo).await.map_err(std::io::Error::from)?
}

/// The changes of a project, each in a file named by the time.
struct History {
    dir: PathBuf,
}

impl History {
    fn of(dir: &Path, root: &Path) -> Self {
        let digest = Sha256::digest(root.to_string_lossy().as_bytes());
        let name: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
        Self {
            dir: dir.join(name),
        }
    }

    /// Returns the files of all changes, the oldest first.
    fn files(&self) -> Vec<PathBuf> {
        let entries = fs::read_dir(&self.dir).into_iter().flatten().flatten();
        let mut files: Vec<PathBuf> = entries
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "json")
            })
            .collect();
        files.sort();
        files
    }

    fn push(&self, change: &Change) -> Result<()> {
        let text = serde_json::to_vec(change)?;
        create_private_dir(&self.dir)?;
        let now = SystemTime::now();
        let since = now.duration_since(UNIX_EPOCH).unwrap_or_default();
        // After all others, even if the clock was set back or they were made in the same moment.
        let files = self.files();
        let newest = files.last().and_then(|file| file.file_stem()?.to_str());
        let newest = newest.and_then(|name| name.parse::<u128>().ok());
        let after = newest.map_or(0, |newest| newest.saturating_add(1));
        let mut time = since.as_millis().max(after);
        let mut file = loop {
            let path = self.dir.join(format!("{time:015}.json"));
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
            {
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => time += 1,
                opened => break opened?,
            }
        };
        file.write_all(&text)?;
        drop(file);

        let files = self.files();
        let surplus = files.len().saturating_sub(MAX_KEPT);
        for (index, file) in files.iter().enumerate() {
            let written = fs::metadata(file).and_then(|metadata| metadata.modified());
            let age = written
                .ok()
                .and_then(|written| now.duration_since(written).ok());
            if index < surplus || age.is_some_and(|age| age > MAX_AGE) {
                let _ = fs::remove_file(file);
            }
        }
        Ok(())
    }

    fn undo(&self, root: &Path, cwd: &Path, dry_run: bool) -> Result<UndoSummary> {
        let mut files = self.files();
        let last = files.pop();
        let last = last.ok_or_else(|| {
            refused("callwake has made no change in this project that it could take back")
        })?;
        let change: Change = serde_json::from_slice(&fs::read(&last)?)?;
        // The files may be links by now, or in a directory that is one.
        let confined = |path: &Path| {
            confine_path_in_workspace(path, root, root).is_ok_and(|confined| confined == path)
        };
        let is_free = |path: &Path| {
            let parent = path.ancestors().skip(1).find(|dir| dir.exists());
            !path.exists() && parent.is_some_and(confined)
        };
        let display = |path: &Path| format_path_display(path, Some(cwd));

        let mut edits = Edits::default();
        let mut obstacles = Vec::new();
        for file in change.files {
            let path = new_path(&change.moves, &file.path);
            let is_unchanged =
                confined(&path) && fs::read(&path).is_ok_and(|text| text == file.new.as_bytes());
            if !is_unchanged {
                obstacles.push(display(&path));
            }
            edits.files.push(FileChange {
                path,
                old: file.new.into_bytes(),
                new: file.old.into_bytes(),
                places: 1,
            });
        }
        for (from, to) in change.moves.into_iter().rev() {
            let is_known = obstacles.contains(&display(&to));
            if !is_known && !(confined(&to) && is_free(&from)) {
                obstacles.push(display(&to));
            }
            edits.moves.push((to, from));
        }
        if !obstacles.is_empty() {
            return Err(refused(format!(
                "to take back \"{}\", these would have to be as it has left them: {}",
                change.label,
                describe_list(&obstacles)
            )));
        }
        let mut summary = UndoSummary {
            change: change.label,
            outcome: ChangeOutcome::Planned,
            files: edits.files.iter().map(|file| display(&file.path)).collect(),
            moved: edits
                .moves
                .iter()
                .map(|(from, to)| (display(from), display(to)))
                .collect(),
            left: files.len(),
        };
        if !dry_run {
            // Puts all of it back if any of it fails.
            Applied::write(edits)?.keep();
            for dir in change.created.iter().rev().filter(|dir| confined(dir)) {
                // Fails if something else is in there by now.
                let _ = fs::remove_dir(dir);
            }
            fs::remove_file(&last)?;
            summary.outcome = ChangeOutcome::Done;
        }
        Ok(summary)
    }
}

/// Creates a directory that others on the same computer cannot look into.
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

pub fn format_undo_text(summary: &UndoSummary) -> String {
    let is_planned = summary.outcome == ChangeOutcome::Planned;
    let verb = if is_planned {
        "Would take back"
    } else {
        "Taken back"
    };
    let mut lines = vec![format!("{verb}: {}", summary.change)];
    let moved = summary.moved.iter();
    lines.extend(moved.map(|(from, to)| format!("  {from} -> {to}")));
    if !summary.files.is_empty() {
        lines.push(format!("  {}", describe_list(&summary.files)));
    }
    if summary.left > 0 && !is_planned {
        lines.push(format!(
            "{} earlier can be taken back as well",
            summary.left
        ));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Project {
        _tmp: tempfile::TempDir,
        root: PathBuf,
        history: History,
    }

    impl Project {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let base = fs::canonicalize(tmp.path()).unwrap();
            let root = base.join("project");
            fs::create_dir(&root).unwrap();
            Self {
                history: History::of(&base.join("undo"), &root),
                root,
                _tmp: tmp,
            }
        }

        /// Writes a file and changes it afterwards.
        fn change(&self, name: &str, old: &str, new: &str) -> FileChange {
            let path = self.root.join(name);
            fs::write(&path, old).unwrap();
            FileChange {
                path,
                old: old.into(),
                new: new.into(),
                places: 1,
            }
        }

        fn apply(&self, label: &str, files: Vec<FileChange>, moves: Vec<(&str, &str)>) {
            let path = |name: &str| self.root.join(name);
            let moves = moves.into_iter().map(|(a, b)| (path(a), path(b))).collect();
            let kept = Applied::write(Edits { files, moves }).unwrap().keep();
            let change = kept.into_change(&self.root, label.to_string()).unwrap();
            self.history.push(&change).unwrap();
        }

        fn undo(&self) -> Result<UndoSummary> {
            self.history.undo(&self.root, &self.root, false)
        }

        fn read(&self, name: &str) -> Option<String> {
            fs::read_to_string(self.root.join(name)).ok()
        }
    }

    #[test]
    fn changes_are_taken_back_one_after_the_other() {
        let project = Project::new();
        assert!(project.undo().is_err());
        let first = project.change("a.ts", "one", "two");
        project.apply("first", vec![first], vec![]);
        let second = FileChange {
            path: project.root.join("a.ts"),
            old: "two".into(),
            new: "three".into(),
            places: 1,
        };
        project.apply("second", vec![second], vec![("a.ts", "new/deep/b.ts")]);
        assert_eq!(project.read("new/deep/b.ts").as_deref(), Some("three"));

        let plan = project.history.undo(&project.root, &project.root, true);
        assert_eq!(plan.unwrap().outcome, ChangeOutcome::Planned);
        assert_eq!(project.read("new/deep/b.ts").as_deref(), Some("three"));

        let summary = project.undo().unwrap();
        assert_eq!((summary.change.as_str(), summary.left), ("second", 1));
        assert_eq!(project.read("a.ts").as_deref(), Some("two"));
        assert!(!project.root.join("new").exists());
        let text = format_undo_text(&summary);
        let expected = "Taken back: second\n  new/deep/b.ts -> a.ts\n  new/deep/b.ts\n\
                        1 earlier can be taken back as well";
        assert_eq!(text, expected);
        assert_eq!(project.undo().unwrap().left, 0);
        assert_eq!(project.read("a.ts").as_deref(), Some("one"));
        assert!(project.undo().is_err());
    }

    #[test]
    fn nothing_that_was_written_since_is_lost() {
        let project = Project::new();
        let a = project.change("a.ts", "a", "a2");
        let b = project.change("b.ts", "b", "b2");
        project.apply("both", vec![a, b], vec![("b.ts", "c.ts")]);
        for (name, text) in [("a.ts", "mine"), ("c.ts", "mine"), ("b.ts", "another")] {
            let old = project.read(name);
            fs::write(project.root.join(name), text).unwrap();
            let error = project.undo().unwrap_err().to_string();
            assert!(error.contains("\"both\""), "{error}");
            assert_eq!(project.read(name).as_deref(), Some(text));
            match old {
                Some(old) => fs::write(project.root.join(name), old).unwrap(),
                None => fs::remove_file(project.root.join(name)).unwrap(),
            }
        }
        project.undo().unwrap();
        let texts = ["a.ts", "b.ts", "c.ts"].map(|name| project.read(name));
        assert_eq!(texts, [Some("a".into()), Some("b".into()), None]);
    }

    #[test]
    fn the_order_of_changes_does_not_depend_on_the_clock() {
        let project = Project::new();
        let first = project.change("a.ts", "1", "2");
        project.apply("first", vec![first], vec![]);
        // The clock is set back after that.
        let file = project.history.files().remove(0);
        let time: u128 = file.file_stem().unwrap().to_str().unwrap().parse().unwrap();
        let later = file.with_file_name(format!("{:015}.json", time + 3_600_000));
        fs::rename(file, later).unwrap();
        for (label, old, new) in [("second", "2", "3"), ("third", "3", "4")] {
            let change = project.change("a.ts", old, new);
            project.apply(label, vec![change], vec![]);
        }
        for label in ["third", "second", "first"] {
            assert_eq!(project.undo().unwrap().change, label);
        }
        assert_eq!(project.read("a.ts").as_deref(), Some("1"));
    }

    #[test]
    fn only_the_latest_changes_are_kept() {
        let project = Project::new();
        for index in 0..MAX_KEPT + 3 {
            let change = project.change("a.ts", &format!("{index}"), &format!("{}", index + 1));
            project.apply(&format!("change {index}"), vec![change], vec![]);
        }
        assert_eq!(project.history.files().len(), MAX_KEPT);
        let summary = project.undo().unwrap();
        assert_eq!(summary.change, format!("change {}", MAX_KEPT + 2));
        assert_eq!(summary.left, MAX_KEPT - 1);
    }
}
