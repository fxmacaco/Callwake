//! What is special about `clangd`, the language server for C and C++.
//!
//! It takes every file on its own and learns from `compile_commands.json` how the compiler is called
//! for it. Without that, it has to guess where headers are, and finds uses of a symbol only in files
//! that are open.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};
use std::{env, fs};

use serde_json::{json, Value};
use tokio::time::timeout;

use crate::daemon::files::read_source_text;
use crate::daemon::registry::{find_executable_in_dir, ResolvedServer};
use crate::daemon::sync::ContentId;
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

/// Changes the options from the other files.
const CONFIG_FILE: &str = ".clangd";

/// Files with options that are larger are only told apart by their size and time.
const MAX_COMPARED_BYTES: u64 = 256 * 1024;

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

/// Returns the file with the options for everything around `file`, unless the nearest one with any is
/// [`COMMANDS_FILE`].
fn flags_of(file: &Path) -> Option<PathBuf> {
    let flags = file.ancestors().skip(1).map(|dir| dir.join(FLAGS_FILE));
    let flags = flags.clone().find(|flags| flags.is_file())?;
    let commands = compile_commands_of(file);
    let is_nearer = |commands: PathBuf| {
        let dir = commands.parent().map(|dir| match dir.ends_with("build") {
            true => dir.parent().unwrap_or(dir),
            false => dir,
        });
        dir.zip(flags.parent())
            .is_some_and(|(dir, other)| dir.starts_with(other))
    };
    (!commands.is_some_and(is_nearer)).then_some(flags)
}

/// Returns the options in the `text` of [`FLAGS_FILE`], one per line.
fn options_in(text: &str) -> Vec<String> {
    let lines = text.lines().map(str::trim);
    let options = lines.filter(|line| !line.is_empty() && !line.starts_with('#'));
    options.map(str::to_string).collect()
}

/// What `clangd` has read about how to compile the files of a project. It looks at most every five
/// seconds whether that is still true, so it has to be restarted after a change.
#[derive(Debug, Default)]
pub struct KnownOptions(HashMap<PathBuf, Option<Stamp>>);

/// Tells one version of a file from another.
type Stamp = (u64, Option<SystemTime>, Option<ContentId>);

impl KnownOptions {
    /// Returns true if any options for `file` are different from what they were in an earlier call,
    /// for it or for another file.
    pub fn have_changed(&mut self, file: &Path) -> bool {
        let dirs = file.ancestors().skip(1);
        let places = dirs.flat_map(|dir| {
            [
                dir.join(COMMANDS_FILE),
                dir.join("build").join(COMMANDS_FILE),
                dir.join(FLAGS_FILE),
                dir.join(CONFIG_FILE),
            ]
        });
        let mut changed = false;
        for place in places {
            let stamp = stamp_of(&place);
            let known = self.0.entry(place).or_insert(stamp);
            changed |= *known != stamp;
        }
        changed
    }
}

fn stamp_of(path: &Path) -> Option<Stamp> {
    let metadata = fs::metadata(path)
        .ok()
        .filter(|metadata| metadata.is_file())?;
    let size = metadata.len();
    let content = (size <= MAX_COMPARED_BYTES).then(|| ContentId::of_file(path));
    Some((size, metadata.modified().ok(), content.flatten()))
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
    /// of Windows, for example, do not define `BOOL` there. With [`FLAGS_FILE`], it takes it for C, even
    /// if the options are only for C++.
    pub(crate) async fn tell_header_language(&self, path: &Path) -> Result<()> {
        let is_header = path.extension().is_some_and(|extension| extension == "h");
        if !is_header || self.progress().signal() != ReadinessSignal::EveryVersion {
            return Ok(());
        }
        let (header, root) = (path.to_path_buf(), self.diagnostics_root().to_path_buf());
        let known = self.is_c_project.get().copied();
        let fallback_flags = self.fallback_flags.clone();
        let find = move || {
            if is_objective_c(&header) {
                return None;
            }
            let (options, dir) = if let Some(flags) = flags_of(&header) {
                (options_in(&read_source_text(&flags).ok()?), flags)
            } else if has_compile_commands(&header) {
                return None;
            } else {
                (fallback_flags, header)
            };
            let is_c = match named_language(&options) {
                NamedLanguage::Any => known.unwrap_or_else(|| is_c_project(&root)),
                NamedLanguage::C => true,
                NamedLanguage::Cpp => false,
                NamedLanguage::Explicit => return None,
            };
            Some((is_c, options, dir))
        };
        let found = tokio::task::spawn_blocking(find)
            .await
            .map_err(DaemonError::BackgroundTask)?;
        let Some((is_c, options, place)) = found else {
            return Ok(());
        };
        if named_language(&options) == NamedLanguage::Any {
            let _ = self.is_c_project.set(is_c);
        }
        let (file, dir) = (display(path), display(place.parent().unwrap_or(&place)));
        let mut command = vec!["clang".to_string()];
        command.extend(options);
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

/// What the options of a compiler say about the language.
#[derive(Debug, PartialEq, Eq)]
enum NamedLanguage {
    Any,
    /// A version of C.
    C,
    /// A version of C++.
    Cpp,
    /// The one to use for every file, no matter what it is called.
    Explicit,
}

fn named_language(options: &[String]) -> NamedLanguage {
    let is_explicit =
        |option: &String| option.starts_with("-x") || option.starts_with("--language");
    if options.iter().any(is_explicit) {
        return NamedLanguage::Explicit;
    }
    let mut versions = options.iter().rev().filter_map(|option| {
        let option = option.trim_start_matches(['-', '/']);
        option.strip_prefix("std=").or(option.strip_prefix("std:"))
    });
    match versions.next() {
        Some(version) if version.contains("++") => NamedLanguage::Cpp,
        Some(_) => NamedLanguage::C,
        None => NamedLanguage::Any,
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
    fn options_name_the_language() {
        let named = |text: &str| named_language(&options_in(text));
        assert_eq!(named("# all\n\n-Icore\n"), NamedLanguage::Any);
        assert_eq!(named("-std=c++17\n  -Icore  \n"), NamedLanguage::Cpp);
        assert_eq!(named("-std=c++17\n-std=gnu11\n"), NamedLanguage::C);
        assert_eq!(named("--std=gnu++20\n"), NamedLanguage::Cpp);
        assert_eq!(named("-std=c++17\n-xc++\n"), NamedLanguage::Explicit);
    }

    #[test]
    fn the_nearest_options_count() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let header = root.join("lib/src/a.h");
        fs::create_dir_all(root.join("lib/build")).unwrap();
        fs::create_dir_all(root.join("lib/src")).unwrap();
        let mut known = KnownOptions::default();
        assert!(!known.have_changed(&header));
        assert_eq!(flags_of(&header), None);

        let flags = root.join(FLAGS_FILE);
        fs::write(&flags, "-Da\n").unwrap();
        assert!(known.have_changed(&header));
        assert_eq!(flags_of(&header), Some(flags.clone()));

        let mut known = KnownOptions::default();
        assert!(!known.have_changed(&header));
        fs::write(&flags, "-Db\n").unwrap();
        assert!(known.have_changed(&root.join("main.cpp")));

        fs::write(root.join("lib/build").join(COMMANDS_FILE), "[]").unwrap();
        assert_eq!(flags_of(&header), None);
        fs::write(root.join("lib/src").join(FLAGS_FILE), "").unwrap();
        assert_eq!(
            flags_of(&header),
            Some(root.join("lib/src").join(FLAGS_FILE))
        );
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
