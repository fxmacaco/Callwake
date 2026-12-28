//! Decides which programs of a workspace may run.
//!
//! A workspace may be a fresh clone of somebody else's repository, so its programs only run after
//! the user has listed it in `trusted_workspaces` of the global configuration.

use std::fs;
use std::path::{Component, Path, PathBuf};

use serde_json::Value;

use crate::daemon::files::read_text_within;
use crate::daemon::registry::GlobalConfig;
use crate::daemon::root::{
    canonicalize_best_effort, confine_path_to_workspace, enclosing_checkout, is_path_within_root,
    literal_path, MAX_LINKS,
};
use crate::error::CallwakeError;

/// Directories that hold a Python environment by convention.
pub const VENV_DIRS: [&str; 3] = [".venv", "venv", ".conda"];

/// Interpreters in such a directory.
const VENV_PYTHONS: [&str; 4] = [
    "bin/python",
    "bin/python3",
    "Scripts/python.exe",
    "python.exe",
];

/// What the user allows to run in one workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceTrust {
    /// The workspace directory and those around it that belong to the same git checkout, closest
    /// first.
    dirs: Vec<PathBuf>,
    /// The last one of `dirs` without links.
    boundary: PathBuf,
    /// Trusted directories that contain the workspace or lie in it.
    trusted: Vec<PathBuf>,
}

impl WorkspaceTrust {
    pub fn new(root: &Path, global: &GlobalConfig) -> Self {
        let checkout = enclosing_checkout(root).unwrap_or(root);
        let dirs = root
            .ancestors()
            .take_while(|dir| dir.starts_with(checkout))
            .map(Path::to_path_buf)
            .collect();
        let boundary = canonicalize_best_effort(checkout);
        let trusted = global
            .trusted_workspaces
            .iter()
            .filter_map(|dir| fs::canonicalize(dir).ok())
            .filter(|dir| {
                is_path_within_root(&boundary, dir) || is_path_within_root(dir, &boundary)
            })
            .collect();
        Self {
            dirs,
            boundary,
            trusted,
        }
    }

    /// Returns the directories that may contain tools for the workspace, closest first. None of
    /// them is above the root of the git checkout, or above the workspace outside of git.
    pub fn dirs(&self) -> &[PathBuf] {
        &self.dirs
    }

    pub fn boundary(&self) -> &Path {
        &self.boundary
    }

    /// Returns true unless opening the absolute `path` involves a part of the workspace that the
    /// user does not trust. A link there to a program elsewhere counts, because whoever made the
    /// link chose the program. Such links are not followed.
    pub fn allows(&self, path: &Path) -> bool {
        let Some(mut remaining) = literal_path(path) else {
            return false;
        };
        // The part that has been looked at, without links.
        let mut resolved = PathBuf::new();
        let mut links = 0;
        loop {
            let mut components = remaining.components();
            let Some(component) = components.next() else {
                return self.trusts_dir(&resolved);
            };
            let mut rest = components.as_path().to_path_buf();
            match component {
                Component::CurDir => {}
                Component::ParentDir => {
                    resolved.pop();
                }
                Component::Prefix(_) => resolved.push(component),
                Component::RootDir | Component::Normal(_) => {
                    resolved.push(component);
                    if let Ok(target) = fs::read_link(&resolved) {
                        resolved.pop();
                        links += 1;
                        if links > MAX_LINKS || !self.trusts_dir(&resolved) {
                            return false;
                        }
                        rest = target.join(rest);
                    } else if let Ok(existing) = fs::canonicalize(&resolved) {
                        // Has the long form of a short name on Windows, for example.
                        resolved = existing;
                    }
                }
            }
            remaining = rest;
        }
    }

    /// Returns true unless `dir`, which is free of links, is an untrusted part of the workspace.
    fn trusts_dir(&self, dir: &Path) -> bool {
        !is_path_within_root(dir, &self.boundary)
            || self
                .trusted
                .iter()
                .any(|trusted| is_path_within_root(dir, trusted))
    }

    /// Returns true if the user trusts the directory of the project itself.
    pub fn is_trusted(&self) -> bool {
        self.dirs.first().is_some_and(|root| self.allows(root))
    }

    /// Returns the closest TypeScript package that the project has installed.
    pub fn typescript(&self) -> Option<ProjectTypeScript> {
        self.dirs.iter().find_map(|dir| {
            let package = dir.join("node_modules/typescript");
            let manifest = package.join("package.json");
            let tsserver = package.join("lib/tsserver.js");
            if self.allows(&tsserver) {
                let version = fs::read_to_string(manifest)
                    .ok()
                    .and_then(|manifest| version_in(&manifest));
                let found = ProjectTypeScript {
                    version,
                    tsserver: tsserver.is_file().then_some(tsserver),
                    is_withheld: false,
                };
                return (found.tsserver.is_some() || found.is_native()).then_some(found);
            }
            let read = |path: &Path| match read_text_within(&self.boundary, path) {
                Err(CallwakeError::FileNotFound(_)) => None,
                read => Some(read.unwrap_or_default()),
            };
            let manifest = read(&manifest).or_else(|| read(&tsserver))?;
            Some(ProjectTypeScript {
                version: version_in(&manifest),
                tsserver: None,
                is_withheld: true,
            })
        })
    }

    /// Returns the tools of the project that must not be used, or `None` if all of them may.
    pub fn withheld(&self) -> Option<WithheldTools> {
        let is_withheld = self.dirs.iter().any(|dir| !self.allows(dir));
        is_withheld.then(|| WithheldTools {
            trust: self.clone(),
        })
    }
}

/// Tools of an untrusted project that its language server has to do without.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WithheldTools {
    trust: WorkspaceTrust,
}

/// The TypeScript package that a server would load for the project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectTypeScript {
    /// `None` if it does not say which one it is.
    pub version: Option<String>,
    /// The path of its `tsserver.js`, unless it must not be used or has none, like TypeScript 7.
    pub tsserver: Option<PathBuf>,
    /// The user does not trust it.
    pub is_withheld: bool,
}

impl ProjectTypeScript {
    /// Returns true if the compiler is a language server itself instead of coming with `tsserver`.
    pub fn is_native(&self) -> bool {
        self.version.as_deref().is_some_and(is_native_typescript)
    }
}

/// Returns true for versions of TypeScript that speak the language server protocol themselves.
pub fn is_native_typescript(version: &str) -> bool {
    let major = version.split('.').next().unwrap_or_default();
    major.parse().is_ok_and(|major: u32| major >= 7)
}

impl WithheldTools {
    pub fn trust(&self) -> &WorkspaceTrust {
        &self.trust
    }

    /// Returns true if this includes the directory of the project itself.
    pub fn includes_root(&self) -> bool {
        !self.trust.is_trusted()
    }

    /// Returns the Python environment of the project if it must not be used.
    pub fn python_environment(&self) -> Option<PathBuf> {
        self.trust
            .dirs
            .iter()
            .flat_map(|dir| VENV_DIRS.map(|venv| dir.join(venv)))
            .find(
                |venv| match confine_path_to_workspace(venv, &self.trust.boundary) {
                    Ok(venv) => venv.is_dir(),
                    // A link to somewhere else, where some tools keep all environments.
                    Err(err) => !matches!(err, CallwakeError::FileNotFound(_)),
                },
            )
            .filter(|venv| {
                let mut pythons = VENV_PYTHONS.iter().map(|python| venv.join(python));
                !self.trust.allows(venv) || pythons.any(|python| !self.trust.allows(&python))
            })
    }
}

/// Returns the version in the text of a `package.json`.
fn version_in(manifest: &str) -> Option<String> {
    let manifest: Value = serde_json::from_str(manifest).ok()?;
    manifest["version"].as_str().map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::root::tests::link_dir;
    use crate::lsp::uri::display_path;

    fn trust(root: &Path, trusted: &[&Path]) -> WorkspaceTrust {
        let global = GlobalConfig {
            trusted_workspaces: trusted.iter().map(|dir| dir.to_path_buf()).collect(),
            ..GlobalConfig::default()
        };
        WorkspaceTrust::new(root, &global)
    }

    fn dir(path: PathBuf) -> PathBuf {
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn trust_covers_whole_directories_of_the_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let top = fs::canonicalize(tmp.path()).unwrap();
        let repo = dir(top.join("repo"));
        dir(repo.join(".git"));
        let package = dir(repo.join("packages/a"));
        let tool = dir(repo.join("tools"));
        let elsewhere = dir(top.join("elsewhere"));

        let none = trust(&package, &[]);
        assert_eq!(
            none.dirs(),
            [package.clone(), repo.join("packages"), repo.clone()]
        );
        assert!(!none.is_trusted());
        assert!(none.withheld().is_some());
        for path in [&package, &repo, &tool, &tool.join("missing")] {
            assert!(!none.allows(path), "{path:?}");
        }
        assert!(none.allows(&elsewhere));

        for parent in [&repo, &top] {
            let all = trust(&package, &[parent]);
            assert!(all.is_trusted() && all.allows(&tool));
            assert!(all.withheld().is_none());
        }
        let only_package = trust(&package, &[&package]);
        assert!(only_package.is_trusted());
        // The rest of the repository may still have tools that the package needs.
        dir(repo.join(".venv"));
        let withheld = only_package.withheld().unwrap();
        assert_eq!(withheld.python_environment(), Some(repo.join(".venv")));
        dir(package.join(".venv"));
        assert_eq!(withheld.python_environment(), None);
        assert!(!only_package.allows(&tool));
        for unrelated in [&elsewhere, &top.join("missing"), &tool] {
            assert!(!trust(&package, &[unrelated]).is_trusted());
        }
    }

    #[test]
    fn trust_in_a_package_does_not_extend_to_its_repository() {
        let tmp = tempfile::tempdir().unwrap();
        let top = fs::canonicalize(tmp.path()).unwrap();
        let repo = dir(top.join("repo"));
        dir(repo.join(".git"));
        let package = dir(repo.join("packages/a"));
        let evil = dir(repo.join("evil"));
        let elsewhere = dir(top.join("elsewhere"));
        assert!(link_dir(&evil, &package.join("linked")));
        assert!(link_dir(&elsewhere, &package.join("out")));
        assert!(link_dir(&package, &repo.join("back")));
        // A link of the user to one of the repository, which can lead anywhere.
        assert!(link_dir(&elsewhere, &repo.join("jump")));
        assert!(link_dir(&repo.join("jump"), &elsewhere.join("chain")));

        let trust = trust(&package, &[&package]);
        for path in [&package, &package.join("bin"), &package.join("out")] {
            assert!(trust.allows(path), "{path:?}");
        }
        // Windows removes `..` from ordinary paths itself.
        let ordinary = PathBuf::from(display_path(&package));
        for path in [
            ordinary.join("../../evil"),
            package.join("linked"),
            repo.join("back"),
            elsewhere.join("chain"),
            PathBuf::from("relative"),
        ] {
            assert!(!trust.allows(&path), "{path:?}");
        }
        assert!(trust.allows(&ordinary.join("../a")));
        assert!(trust.allows(&ordinary.join("../../../elsewhere")));
    }

    #[test]
    fn links_of_the_workspace_do_not_lead_to_trusted_programs() {
        let tmp = tempfile::tempdir().unwrap();
        let top = fs::canonicalize(tmp.path()).unwrap();
        let repo = dir(top.join("repo"));
        dir(repo.join(".git"));
        let bin = dir(repo.join("bin"));
        let elsewhere = dir(top.join("elsewhere"));
        assert!(link_dir(&elsewhere, &repo.join("out")));
        assert!(link_dir(&bin, &elsewhere.join("in")));

        for trusted in [None, Some(elsewhere.as_path())] {
            let trust = trust(&repo, trusted.as_slice());
            // The repository decides what is behind both.
            assert!(!trust.allows(&repo.join("out")));
            assert!(!trust.allows(&elsewhere.join("in")));
            assert!(trust.allows(&elsewhere));
        }
    }

    #[test]
    fn withheld_tools_are_described_without_running_them() {
        let tmp = tempfile::tempdir().unwrap();
        let top = fs::canonicalize(tmp.path()).unwrap();
        let repo = dir(top.join("repo"));
        dir(repo.join(".git"));
        let package = dir(repo.join("package"));
        dir(top.join(".venv"));
        let withheld = trust(&package, &[]).withheld().unwrap();
        assert_eq!(withheld.python_environment(), None);
        assert_eq!(withheld.trust().typescript(), None);

        let outside = dir(top.join("environments"));
        assert!(link_dir(&outside, &repo.join("venv")));
        assert_eq!(withheld.python_environment(), Some(repo.join("venv")));
        let own = dir(package.join(".venv"));
        assert_eq!(withheld.python_environment(), Some(own));

        for (dir_of, manifest, version) in [
            (&repo, r#"{"version":"5.9.2"}"#, Some("5.9.2")),
            (&package, "{}", None),
        ] {
            let typescript = dir(dir_of.join("node_modules/typescript"));
            fs::write(typescript.join("package.json"), manifest).unwrap();
            let found = withheld.trust().typescript().unwrap();
            assert_eq!(found.version.as_deref(), version);
            assert!(found.is_withheld);
            assert_eq!(found.tsserver, None);
        }
    }

    #[test]
    fn typescript_without_tsserver_only_counts_if_it_is_a_server_itself() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = fs::canonicalize(tmp.path()).unwrap().join("repo");
        let package = repo.join("package");
        let install = |dir: &Path, version: &str| {
            let typescript = dir.join("node_modules/typescript");
            fs::create_dir_all(typescript.join("lib")).unwrap();
            let manifest = format!(r#"{{"version":"{version}"}}"#);
            fs::write(typescript.join("package.json"), manifest).unwrap();
            typescript.join("lib/tsserver.js")
        };
        fs::create_dir_all(repo.join(".git")).unwrap();
        let tsserver = install(&repo, "5.8.3");
        fs::write(&tsserver, "").unwrap();
        // The rest of an installation that went wrong.
        install(&package, "5.9.3");
        let trusted = trust(&package, &[&repo]);
        let found = trusted.typescript().unwrap();
        assert_eq!(found.version.as_deref(), Some("5.8.3"));
        assert_eq!(found.tsserver, Some(tsserver));
        assert!(!found.is_native() && !found.is_withheld);

        install(&package, "7.1.2");
        let found = trusted.typescript().unwrap();
        assert_eq!(found.version.as_deref(), Some("7.1.2"));
        assert_eq!(found.tsserver, None);
        assert!(found.is_native() && !found.is_withheld);
        for (version, is_native) in [("10.0.0-dev.1", true), ("6.9.0", false), ("next", false)] {
            assert_eq!(is_native_typescript(version), is_native, "{version}");
        }
    }
}
