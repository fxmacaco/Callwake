//! Starts `jdtls`, the language server for Java, and waits for its results.
//!
//! It differs from all others in three ways. It is a Java program that comes with a script which
//! needs Python, so it is started without that. It loads a project by running its Gradle or Maven
//! build, together with any annotation processors, so only projects that the user trusts get one. And
//! it reports without saying on which version of a file, so it is asked instead, see
//! [`LspClient::settle_java`].

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::daemon::logger::default_log_dir;
use crate::daemon::registry::{find_executable_in_dir, ResolvedServer};
use crate::error::{CallwakeError, Result};
use crate::lsp::client::LspClient;
use crate::lsp::diagnostics::DiagnosticItem;
use crate::lsp::uri::display_path;
use crate::lsp::verdict::Verdict;

/// Oldest version that the server runs on.
const MIN_JAVA: u32 = 21;

/// Java versions from this one on limit the size of XML files to less than some libraries have.
const JAVA_WITH_XML_LIMITS: u32 = 24;

/// Start of the name of the program to run, followed by its version.
const LAUNCHER: &str = "org.eclipse.equinox.launcher_";

/// Directories with what the server knows about a project are deleted once it was not used for this
/// long.
const KEEP_DATA: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// Written at every start, because the directory itself keeps its time.
const USED_FILE: &str = "last-used";

/// Notification that tells when the project is loaded, and how that went.
pub const STATUS_METHOD: &str = "language/status";

/// Request that returns once all changes are taken into account.
const BUILD_REQUEST: &str = "java/buildWorkspace";

/// Results of [`BUILD_REQUEST`]: succeeded, and finished with errors in the code.
const BUILD_FINISHED: [u64; 2] = [1, 2];

/// Command that reports on a file before it returns.
const REPORT_COMMAND: &str = "java.project.refreshDiagnostics";

/// Reported in place of the numbers of the compiler.
const SYNTAX_CODE: &str = "syntax";

pub fn initialization_options() -> Value {
    json!({
        "settings": {
            "java": {
                "autobuild": { "enabled": true },
                // Otherwise, it asks whether to load a changed build again.
                "configuration": { "updateBuildConfiguration": "automatic" },
                "import": {
                    "gradle": { "enabled": true },
                    "maven": { "enabled": true },
                    "exclusions": [
                        "**/node_modules/**",
                        "**/.metadata/**",
                        "**/archetype-resources/**",
                        "**/META-INF/maven/**"
                    ]
                },
                "maven": { "downloadSources": false },
                "eclipse": { "downloadSources": false },
                "references": { "includeDecompiledSources": false },
                "telemetry": { "enabled": false }
            }
        },
        "extendedClientCapabilities": { "shouldLanguageServerExitOnShutdown": true }
    })
}

/// Fails unless the user trusts the project, whose build the server runs.
pub fn check_trust(server: &ResolvedServer) -> Result<()> {
    if server.trust.as_ref().is_none_or(|trust| trust.is_trusted()) {
        return Ok(());
    }
    Err(CallwakeError::Config(
        "jdtls runs the Gradle or Maven build of a project to load it, so it only starts for \
         projects in trusted_workspaces of the global configuration"
            .to_string(),
    ))
}

/// Returns the program and arguments that start `server` for the project in `root`.
pub fn launch_command(server: &ResolvedServer, root: &Path) -> Result<(PathBuf, Vec<String>)> {
    check_trust(server)?;
    let data = data_dir(root);
    fs::create_dir_all(&data)?;
    fs::write(data.join(USED_FILE), "")?;
    if let Some(parent) = data.parent() {
        delete_unused(parent, &data);
    }
    let workspace = display_path(&data.join("data"));
    let Some((home, launcher)) = find_home(&server.executable) else {
        // Some systems install a script of their own, which knows where everything is.
        let mut args = server.args.clone();
        args.extend(["-data".to_string(), workspace]);
        return Ok((server.executable.clone(), args));
    };
    let (java, version) = find_java(server).ok_or_else(|| {
        CallwakeError::Config(format!(
            "jdtls needs Java {MIN_JAVA} or later, which is neither in JAVA_HOME nor in PATH"
        ))
    })?;
    let mut args = vec![
        "-Declipse.application=org.eclipse.jdt.ls.core.id1".to_string(),
        "-Dosgi.bundles.defaultStartLevel=4".to_string(),
        "-Declipse.product=org.eclipse.jdt.ls.core.product".to_string(),
        "-Dosgi.checkConfiguration=true".to_string(),
        format!(
            "-Dosgi.sharedConfiguration.area={}",
            display_path(&home.join(config_dir(&home)))
        ),
        "-Dosgi.sharedConfiguration.area.readOnly=true".to_string(),
        "-Dosgi.configuration.cascaded=true".to_string(),
        // Keeps `.project`, `.classpath` and `.settings` out of the project.
        "-Djava.import.generatesMetadataFilesAtProjectRoot=false".to_string(),
        "-XX:+UseParallelGC".to_string(),
        "-XX:GCTimeRatio=4".to_string(),
        "-XX:AdaptiveSizePolicyWeight=90".to_string(),
        "-Xmx2G".to_string(),
    ];
    if version >= JAVA_WITH_XML_LIMITS {
        args.push("-Djdk.xml.maxGeneralEntitySizeLimit=0".to_string());
        args.push("-Djdk.xml.totalEntitySizeLimit=0".to_string());
    }
    let rest = [
        "--add-modules=ALL-SYSTEM",
        "--add-opens",
        "java.base/java.util=ALL-UNNAMED",
        "--add-opens",
        "java.base/java.lang=ALL-UNNAMED",
        "-jar",
        &display_path(&launcher),
        "-configuration",
        &display_path(&data.join("config")),
        "-data",
        &workspace,
    ];
    args.extend(rest.map(str::to_string));
    args.extend(server.args.iter().cloned());
    Ok((java, args))
}

/// Finds the directory that contains the server which `executable` starts, and the program in it.
fn find_home(executable: &Path) -> Option<(PathBuf, PathBuf)> {
    let executable = fs::canonicalize(executable).ok()?;
    let around = executable.ancestors().skip(1).take(3);
    let mut homes = around.flat_map(|dir| {
        // The latter two are those of Homebrew and Arch Linux.
        [
            dir.to_path_buf(),
            dir.join("libexec"),
            dir.join("share/java/jdtls"),
        ]
    });
    homes.find_map(|home| {
        let plugins = fs::read_dir(home.join("plugins")).ok()?;
        let mut launchers: Vec<PathBuf> = plugins
            .filter_map(|entry| Some(entry.ok()?.path()))
            .filter(|path| {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                name.starts_with(LAUNCHER) && name.ends_with(".jar")
            })
            .collect();
        launchers.sort();
        Some((home, launchers.pop()?))
    })
}

/// Returns the name of the configuration for this system.
fn config_dir(home: &Path) -> &'static str {
    let (name, arm_name) = if cfg!(windows) {
        ("config_win", "config_win")
    } else if cfg!(target_os = "macos") {
        ("config_mac", "config_mac_arm")
    } else {
        ("config_linux", "config_linux_arm")
    };
    if cfg!(target_arch = "aarch64") && home.join(arm_name).is_dir() {
        arm_name
    } else {
        name
    }
}

/// Returns what keeps `server` from starting on this system, if anything.
pub fn missing_java(server: &ResolvedServer) -> Option<String> {
    let needs_java = find_home(&server.executable).is_some() && find_java(server).is_none();
    needs_java.then(|| format!("needs Java {MIN_JAVA} or later, in PATH or JAVA_HOME"))
}

/// Finds a Java that is recent enough: the one of the user, or any that is installed next to it.
fn find_java(server: &ResolvedServer) -> Option<(PathBuf, u32)> {
    let mut variables = server.environment.iter();
    let java_home = variables.find(|(name, _)| name.eq_ignore_ascii_case("JAVA_HOME"));
    let java_home = java_home.map(|(_, dir)| PathBuf::from(dir).join("bin"));
    let path = server.path_env.as_deref().unwrap_or_default();
    let dirs: Vec<PathBuf> = java_home
        .into_iter()
        .chain(std::env::split_paths(path))
        .collect();
    let mut found = dirs.iter().filter_map(|dir| {
        let java = find_executable_in_dir(dir, "java").filter(|java| server.may_run(java))?;
        // Leads out of directories that only contain links to the real one.
        let real = fs::canonicalize(&java).ok()?;
        Some((java, java_version(real.parent()?.parent()?)?))
    });
    if let Some(found) = found.find(|(_, version)| *version >= MIN_JAVA) {
        return Some(found);
    }
    let siblings = dirs
        .iter()
        .filter(|dir| find_executable_in_dir(dir, "java").is_some())
        .filter_map(|dir| dir.parent()?.parent());
    let system: &[&str] = if cfg!(windows) {
        &[]
    } else {
        &["/usr/lib/jvm", "/Library/Java/JavaVirtualMachines"]
    };
    let mut newest: Option<(PathBuf, u32)> = None;
    for dir in siblings.chain(system.iter().map(Path::new)) {
        for home in fs::read_dir(dir).ok().into_iter().flatten().flatten() {
            for home in [home.path(), home.path().join("Contents/Home")] {
                let java = find_executable_in_dir(&home.join("bin"), "java");
                let Some(java) = java.filter(|java| server.may_run(java)) else {
                    continue;
                };
                let version = java_version(&home).unwrap_or_default();
                let best = newest
                    .as_ref()
                    .map_or(MIN_JAVA - 1, |(_, version)| *version);
                if version > best {
                    newest = Some((java, version));
                }
            }
        }
    }
    newest
}

/// Reads the version from the file that every Java installation contains.
fn java_version(home: &Path) -> Option<u32> {
    let release = fs::read_to_string(home.join("release")).ok()?;
    let mut lines = release.lines();
    let version = lines.find_map(|line| line.strip_prefix("JAVA_VERSION="))?;
    let version = version.trim().trim_matches('"');
    // Java 8 calls itself 1.8.
    let version = version.strip_prefix("1.").unwrap_or(version);
    let digits = version.split(|c: char| !c.is_ascii_digit()).next()?;
    digits.parse().ok()
}

/// Returns where the server keeps what it knows about the project in `root`.
fn data_dir(root: &Path) -> PathBuf {
    let digest = Sha256::digest(display_path(root).as_bytes());
    let name: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    let logs = default_log_dir();
    let cache = logs.parent().unwrap_or(&logs);
    cache.join("jdtls").join(name)
}

/// Deletes the data of projects that were not used for a long time, except for `current`.
fn delete_unused(dir: &Path, current: &Path) {
    let oldest = SystemTime::now().checked_sub(KEEP_DATA);
    for entry in fs::read_dir(dir).ok().into_iter().flatten().flatten() {
        let path = entry.path();
        let used = fs::metadata(path.join(USED_FILE)).and_then(|file| file.modified());
        if path != current && used.is_ok_and(|used| Some(used) < oldest) {
            let _ = fs::remove_dir_all(path);
        }
    }
}

impl LspClient {
    /// Waits until the server has taken all changes of files into account. Returns false if that
    /// takes longer than `limit`.
    pub(crate) async fn build_java(&self, limit: Duration) -> Result<bool> {
        match self
            .request_within(BUILD_REQUEST, json!(false), limit)
            .await
        {
            Ok(status) => Ok(status
                .as_u64()
                .is_some_and(|status| BUILD_FINISHED.contains(&status))),
            Err(CallwakeError::Timeout(_) | CallwakeError::LspRpc { .. }) => Ok(false),
            Err(err) => Err(err),
        }
    }

    /// Asks for the diagnostics of `uri`. Whatever the server reports on its own may be about an
    /// earlier version of any file.
    pub(crate) async fn settle_java(&self, uri: &str, deadline: Instant) -> Result<Verdict> {
        let left = || deadline.saturating_duration_since(Instant::now());
        if !self.build_java(left()).await? {
            return Ok(Verdict::partial(
                "the language server is still building the project",
            ));
        }
        let before = self.lock_diagnostics()?.push_revision(uri);
        let params = json!({
            "command": REPORT_COMMAND,
            "arguments": [uri, "thisFile", false]
        });
        match self
            .request_within("workspace/executeCommand", params, left())
            .await
        {
            Ok(_) | Err(CallwakeError::Timeout(_) | CallwakeError::LspRpc { .. }) => {}
            Err(err) => return Err(err),
        }
        let store = self.lock_diagnostics()?;
        if store.push_revision(uri) == before {
            return Ok(Verdict::partial(
                "the language server has not reported on this version of the file",
            ));
        }
        Ok(store
            .push_gap(uri)
            .map_or_else(Verdict::complete, Verdict::partial))
    }
}

/// Returns the name to report for an error number of the compiler. It has no others, and nothing
/// can be looked up with the numbers.
pub(super) fn code_name(code: &str) -> Option<&'static str> {
    const SYNTAX: u32 = 0x4000_0000;
    let code: u32 = code.parse().ok()?;
    (code & SYNTAX != 0).then_some(SYNTAX_CODE)
}

/// Removes the note that the server could not look at all of a file from `items`, together with
/// what it wrongly takes for errors because of that. Returns what is missing.
pub(super) fn take_gap(items: &mut Vec<DiagnosticItem>) -> Option<&'static str> {
    let is_java = |item: &DiagnosticItem| item.source.as_deref() == Some("Java");
    let mut has = |text: &str| {
        let count = items.len();
        items.retain(|item| !(is_java(item) && item.message.contains(text)));
        items.len() < count
    };
    if has("is not on the classpath of project") {
        // Everything that the file imports seems to be missing.
        items.retain(|item| !is_java(item) || item.code.as_deref() == Some(SYNTAX_CODE));
        return Some(
            "outside of the source folders of the project, so only its syntax was checked",
        );
    }
    has("only syntax errors are reported").then_some(
        "the file belongs to no Java project that could be loaded, so only its syntax was checked",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::registry::{GlobalConfig, ResolutionSource};
    use crate::daemon::trust::WorkspaceTrust;

    #[test]
    fn only_syntax_errors_of_files_outside_the_project_are_kept() {
        let report = |lines: &[(&str, &str)]| -> Vec<DiagnosticItem> {
            let items = lines.iter().map(|(code, message)| {
                let position = json!({ "line": 0, "character": 0 });
                let range = json!({ "start": position, "end": position });
                let item = json!({
                    "range": range, "code": code, "message": message, "source": "Java"
                });
                DiagnosticItem::from_lsp_value("file:///a/Old.java".into(), &item).unwrap()
            });
            items.collect()
        };
        let codes = |items: &[DiagnosticItem]| -> Vec<Option<String>> {
            items.iter().map(|item| item.code.clone()).collect()
        };
        let missing = ("570425394", "Missing cannot be resolved");
        let syntax = ("1610612976", "Syntax error, insert \")\"");
        let syntax_code = Some(SYNTAX_CODE.to_string());

        let mut items = report(&[missing, syntax]);
        assert_eq!(take_gap(&mut items), None);
        assert_eq!(codes(&items), [None, syntax_code.clone()]);

        let outside = "Old.java is not on the classpath of project shop, it will not be compiled";
        let mut items = report(&[("32", outside), missing, syntax]);
        assert!(take_gap(&mut items).unwrap().contains("source folders"));
        assert_eq!(codes(&items), std::slice::from_ref(&syntax_code));

        let alone = "Old.java is a non-project file, only syntax errors are reported";
        let mut items = report(&[("16", alone), syntax]);
        assert!(take_gap(&mut items).unwrap().contains("no Java project"));
        assert_eq!(codes(&items), [syntax_code]);
    }

    fn java_home(dir: &Path, version: &str) -> PathBuf {
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(dir.join("release"), format!("JAVA_VERSION=\"{version}\"\n")).unwrap();
        let java = bin.join(if cfg!(windows) { "java.exe" } else { "java" });
        fs::write(&java, "").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&java, fs::Permissions::from_mode(0o755)).unwrap();
        }
        java
    }

    fn server(dir: &Path, javas: &[&Path]) -> ResolvedServer {
        let bins = javas.iter().map(|home| home.join("bin"));
        ResolvedServer {
            preset_id: "jdtls".to_string(),
            executable: dir.join("jdtls/bin/jdtls"),
            args: Vec::new(),
            source: ResolutionSource::SystemPath,
            path_env: Some(std::env::join_paths(bins).unwrap()),
            environment: Vec::new(),
            trust: None,
        }
    }

    #[test]
    fn a_recent_java_is_found() {
        let tmp = tempfile::tempdir().unwrap();
        let [old, recent, newest] = ["jdk8", "jdk21", "jdk25"].map(|name| tmp.path().join(name));
        java_home(&old, "1.8.0_442");
        let recent_java = java_home(&recent, "21.0.4");
        assert_eq!(java_version(&old), Some(8));

        let both = server(tmp.path(), &[&old, &recent]);
        assert_eq!(find_java(&both), Some((recent_java.clone(), 21)));
        // Next to one that is too old.
        let only_old = server(tmp.path(), &[&old]);
        let newest_java = java_home(&newest, "25.0.1");
        assert_eq!(find_java(&only_old), Some((newest_java.clone(), 25)));
        let mut with_home = both;
        with_home.environment = vec![("JAVA_HOME".into(), newest.into())];
        assert_eq!(find_java(&with_home), Some((newest_java, 25)));
    }

    #[test]
    fn the_server_is_started_without_its_script() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("jdtls");
        for dir in ["bin", "plugins"] {
            fs::create_dir_all(home.join(dir)).unwrap();
        }
        fs::write(home.join("bin/jdtls"), "").unwrap();
        assert_eq!(find_home(&home.join("bin/jdtls")), None);
        for name in [
            "org.eclipse.equinox.launcher.win32.win32.x86_64_1.2.jar",
            "org.eclipse.equinox.launcher_1.7.0.jar",
        ] {
            fs::write(home.join("plugins").join(name), "").unwrap();
        }
        let (found, launcher) = find_home(&home.join("bin/jdtls")).unwrap();
        assert_eq!(found, fs::canonicalize(&home).unwrap());
        assert!(launcher.ends_with("org.eclipse.equinox.launcher_1.7.0.jar"));
    }

    #[test]
    fn builds_only_run_in_trusted_projects() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let mut server = server(&root, &[]);
        server.trust = Some(WorkspaceTrust::new(&root, &GlobalConfig::default()));
        let error = launch_command(&server, &root).unwrap_err().to_string();
        assert!(error.contains("trusted_workspaces"), "{error}");

        let trusted = GlobalConfig {
            trusted_workspaces: vec![root.clone()],
            ..GlobalConfig::default()
        };
        server.trust = Some(WorkspaceTrust::new(&root, &trusted));
        assert!(check_trust(&server).is_ok());
    }

    #[test]
    fn unused_data_is_deleted() {
        let tmp = tempfile::tempdir().unwrap();
        for (name, days) in [("old", 31), ("recent", 29), ("current", 99)] {
            let dir = tmp.path().join(name);
            fs::create_dir_all(&dir).unwrap();
            let file = fs::File::create(dir.join(USED_FILE)).unwrap();
            let used = SystemTime::now() - Duration::from_secs(days * 24 * 60 * 60);
            file.set_modified(used).unwrap();
        }
        // Not made by this program, for all it knows.
        fs::create_dir_all(tmp.path().join("other")).unwrap();
        delete_unused(tmp.path(), &tmp.path().join("current"));
        let left = |name: &str| tmp.path().join(name).exists();
        assert_eq!(
            ["old", "recent", "current", "other"].map(left),
            [false, true, true, true]
        );
        assert_ne!(data_dir(Path::new("/a")), data_dir(Path::new("/b")));
    }
}
