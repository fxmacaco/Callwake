//! What is special about `clangd`, the language server for C and C++.
//!
//! It takes every file on its own and learns from `compile_commands.json` how the compiler is called
//! for it. Without that, it has to guess where headers are, and finds uses of a symbol only in files
//! that are open.

use std::env;
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde_json::{json, Value};
use tokio::time::timeout;

use crate::daemon::files::read_source_text;
use crate::daemon::registry::{find_executable_in_dir, ResolvedServer};
use crate::error::{CallwakeError, DaemonError, Result};
use crate::lsp::client::LspClient;
use crate::lsp::readiness::ReadinessSignal;
use crate::lsp::settle::DiagnosticsTarget;
use crate::lsp::uri::{display_path, strip_windows_verbatim_prefix};
use crate::lsp::verdict::Verdict;
use crate::tools::sources::has_source_file;

/// Code of the error about a header that does not exist.
const MISSING_HEADER: &str = "pp_file_not_found";

/// Compilers that `clangd` may ask for the directories with their headers.
const COMPILERS: [&str; 6] = ["gcc", "g++", "cc", "c++", "clang", "clang++"];

/// Notification that tells what the server does with a file.
pub const FILE_STATUS_METHOD: &str = "textDocument/clangd.fileStatus";

const COMMANDS_FILE: &str = "compile_commands.json";

/// Contains the options for all files below its directory.
const FLAGS_FILE: &str = "compile_flags.txt";

pub fn initialization_options(server: &ResolvedServer) -> Value {
    json!({
        "fallbackFlags": fallback_flags(server),
        // Asks for [`FILE_STATUS_METHOD`].
        "clangdFileStatus": true
    })
}

/// Returns the arguments that `server` gets besides those of the user.
pub fn extra_args(server: &ResolvedServer) -> Vec<String> {
    let mut args = vec!["--log=error".to_string()];
    // The project says with which options to run the compiler, and some of these load code.
    if server.trust.as_ref().is_none_or(|trust| trust.is_trusted()) {
        let compilers: Vec<String> = find_programs(server, &COMPILERS)
            .iter()
            .map(|path| display_path(path))
            // They are separated by commas, and may contain patterns.
            .filter(|path| !path.contains([',', '*']))
            .collect();
        if !compilers.is_empty() {
            args.push(format!("--query-driver={}", compilers.join(",")));
        }
    }
    args
}

/// Returns compiler options for files that nothing else is known about.
fn fallback_flags(server: &ResolvedServer) -> Vec<String> {
    // By default, it uses the headers of Visual Studio, whether there are any or not.
    let has_visual_studio = || {
        let is_set = |name: &str| server.environment.iter().any(|(key, _)| key == name);
        let installer = "Microsoft Visual Studio/Installer/vswhere.exe";
        is_set("INCLUDE")
            || env::var_os("ProgramFiles(x86)")
                .is_some_and(|dir| Path::new(&dir).join(installer).is_file())
    };
    if !cfg!(windows) || has_visual_studio() || find_programs(server, &["gcc"]).is_empty() {
        return Vec::new();
    }
    vec![format!("--target={}-w64-windows-gnu", env::consts::ARCH)]
}

fn find_programs(server: &ResolvedServer, names: &[&str]) -> Vec<PathBuf> {
    let path = server.path_env.as_deref().unwrap_or_default();
    let dirs: Vec<PathBuf> = env::split_paths(path).collect();
    let in_dirs = |name: &&str| {
        let found = dirs.iter().map(|dir| find_executable_in_dir(dir, name));
        found.flatten().collect::<Vec<_>>()
    };
    let found = names.iter().flat_map(in_dirs);
    found.filter(|program| server.may_run(program)).collect()
}

/// Returns true if `clangd` knows all files of the project that `file` belongs to.
pub fn has_compile_commands(file: &Path) -> bool {
    compile_commands_of(file).is_some()
}

/// Returns the file from which `clangd` learns how `file` is compiled.
pub(crate) fn compile_commands_of(file: &Path) -> Option<PathBuf> {
    let mut places = file.ancestors().skip(1).flat_map(|dir| {
        [
            dir.join(COMMANDS_FILE),
            dir.join("build").join(COMMANDS_FILE),
        ]
    });
    places.find(|place| place.is_file())
}

fn has_flags(file: &Path) -> bool {
    let mut dirs = file.ancestors().skip(1);
    dirs.any(|dir| dir.join(FLAGS_FILE).is_file())
}

impl LspClient {
    /// Waits for the report on the version of `target`. There is one for each.
    ///
    /// The first one may still be about the old headers. Once these are read, the server says that it
    /// is idle, see [`FILE_STATUS_METHOD`], although it only now has what it takes for the final
    /// report. It works on that before anything else that it is asked about the file.
    pub(crate) async fn settle_clangd(
        &self,
        target: &DiagnosticsTarget<'_>,
        deadline: Instant,
    ) -> Result<Verdict> {
        let mut activity = self.subscribe_activity();
        loop {
            activity.borrow_and_update();
            if !self.is_alive() {
                return Err(CallwakeError::ServerExited(
                    "process ended while waiting for diagnostics".into(),
                ));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(Verdict::partial(
                    "the language server has not reported on this version of the file",
                ));
            }
            let has_read_headers = {
                let store = self.lock_diagnostics()?;
                store.has_fresh_push(target.uri, target.push_baseline, target.version)
                    && store.is_push_final(target.uri)
            };
            if has_read_headers {
                let params = json!({ "textDocument": { "uri": target.uri } });
                let answer = self.request_within("textDocument/documentSymbol", params, remaining);
                match answer.await {
                    // Not every file has symbols, but the answer came in its turn.
                    Ok(_) | Err(CallwakeError::LspRpc { .. }) => {
                        return self.clangd_verdict(target.uri)
                    }
                    Err(CallwakeError::Timeout(_)) => continue,
                    Err(err) => return Err(err),
                }
            }
            let _ = timeout(remaining, activity.changed()).await;
        }
    }

    fn clangd_verdict(&self, uri: &str) -> Result<Verdict> {
        let store = self.lock_diagnostics()?;
        Ok(match store.push_message_with_code(uri, MISSING_HEADER) {
            Some(message) => Verdict::partial(format!(
                "{message}, which may hide errors and lead to others; the include directories come \
                 from {COMMANDS_FILE} or {FLAGS_FILE}"
            )),
            None => Verdict::complete(),
        })
    }

    /// Tells the server which language the header at `path` is in: C if the whole project is, and else
    /// C++. On its own, it would take it for Objective-C++, in which some of both is wrong. The headers
    /// of Windows, for example, do not define `BOOL` there.
    pub(crate) async fn tell_header_language(&self, path: &Path) -> Result<()> {
        let is_header = path.extension().is_some_and(|extension| extension == "h");
        if !is_header || self.progress().signal() != ReadinessSignal::EveryVersion {
            return Ok(());
        }
        let (header, root) = (path.to_path_buf(), self.diagnostics_root().to_path_buf());
        let known = self.is_c_project.get().copied();
        let find = move || {
            if has_compile_commands(&header) || has_flags(&header) || is_objective_c(&header) {
                return None;
            }
            Some(known.unwrap_or_else(|| is_c_project(&root)))
        };
        let found = tokio::task::spawn_blocking(find)
            .await
            .map_err(DaemonError::BackgroundTask)?;
        let Some(is_c) = found else {
            return Ok(());
        };
        let _ = self.is_c_project.set(is_c);
        let (file, dir) = (display(path), display(path.parent().unwrap_or(path)));
        let mut command = vec!["clang".to_string()];
        command.extend(self.fallback_flags.iter().cloned());
        command.push(if is_c { "-xc-header" } else { "-xc++-header" }.to_string());
        command.push(file.clone());
        let settings = json!({
            "compilationDatabaseChanges": {
                file: { "workingDirectory": dir, "compilationCommand": command }
            }
        });
        self.notify(
            "workspace/didChangeConfiguration",
            json!({ "settings": settings }),
        )
        .await
    }
}

/// Returns `path` in the notation of the system, which the server compares it in.
fn display(path: &Path) -> String {
    strip_windows_verbatim_prefix(&path.to_string_lossy())
}

/// Returns true if the header at `path` contains anything that is neither C nor C++.
fn is_objective_c(path: &Path) -> bool {
    const DIRECTIVES: [&str; 5] = ["#import", "@interface", "@protocol", "@class", "@import"];
    read_source_text(path).is_ok_and(|text| {
        let mut lines = text.lines().map(str::trim_start);
        lines.any(|line| DIRECTIVES.iter().any(|word| line.starts_with(word)))
    })
}

/// Returns true if there is source code in C and none in C++ below `root`.
fn is_c_project(root: &Path) -> bool {
    let has = |extensions: &[&str]| {
        has_source_file(root, |path| {
            let extension = path.extension().and_then(|extension| extension.to_str());
            extension.is_some_and(|extension| extensions.contains(&extension))
        })
    };
    has(&["c"]) && !has(&["cc", "cpp", "cxx", "hh", "hpp", "hxx"])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::registry::{GlobalConfig, ResolutionSource};
    use crate::daemon::trust::WorkspaceTrust;
    use std::fs;

    #[test]
    fn compilers_are_only_asked_in_trusted_projects() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let [bin, project] = ["bin", "project"].map(|name| root.join(name));
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(&project).unwrap();
        let gcc = bin.join(if cfg!(windows) { "gcc.exe" } else { "gcc" });
        fs::write(&gcc, "").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&gcc, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut server = ResolvedServer {
            preset_id: "clangd".to_string(),
            executable: bin.join("clangd"),
            args: Vec::new(),
            source: ResolutionSource::SystemPath,
            path_env: Some(bin.into()),
            environment: Vec::new(),
            trust: Some(WorkspaceTrust::new(&project, &GlobalConfig::default())),
        };
        assert_eq!(extra_args(&server), ["--log=error"]);
        let trusted = GlobalConfig {
            trusted_workspaces: vec![project.clone()],
            ..GlobalConfig::default()
        };
        server.trust = Some(WorkspaceTrust::new(&project, &trusted));
        let expected = format!("--query-driver={}", display_path(&gcc));
        assert_eq!(extra_args(&server)[1..], [expected]);
    }

    #[test]
    fn objective_c_is_recognized_by_its_directives() {
        let tmp = tempfile::tempdir().unwrap();
        let header = tmp.path().join("a.h");
        for (text, expected) in [
            ("#import <Foundation/Foundation.h>\n", true),
            ("#pragma once\n  @interface Shop : NSObject\n@end\n", true),
            ("#include <windows.h>\n// see #import\nBOOL f();\n", false),
            ("", false),
        ] {
            fs::write(&header, text).unwrap();
            assert_eq!(is_objective_c(&header), expected, "{text}");
        }
    }

    #[test]
    fn projects_without_any_cpp_are_c() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/a.h"), "").unwrap();
        assert!(!is_c_project(&root));
        fs::write(root.join("src/a.c"), "").unwrap();
        assert!(is_c_project(&root));
        fs::write(root.join("b.cpp"), "").unwrap();
        assert!(!is_c_project(&root));
    }

    #[test]
    fn compile_commands_are_found_like_clangd_does() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("src/a/b.c");
        assert!(!has_compile_commands(&file));
        fs::create_dir_all(tmp.path().join("build")).unwrap();
        fs::write(tmp.path().join("build").join(COMMANDS_FILE), "[]").unwrap();
        assert!(has_compile_commands(&file));
    }
}
