//! `callwake setup`: installs the language servers that the projects in a directory need, and sets
//! up the clients.
//!
//! Everything it is about to do is listed before it does anything. Most servers have an installer,
//! which is run. `clangd` and `jdtls` have none that works everywhere, so they are downloaded from
//! their makers, but only the exact versions whose checksums are part of this program.

use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;
use std::{env, fs};

use tokio::process::Command;

use crate::daemon::registry::{
    add_trusted_workspace, default_global_config_path, load_user_config, resolve_in_path,
    search_server, GlobalConfig, ServerPreset, ServerSearch,
};
use crate::daemon::root::{resolve_workspace, Language};
use crate::daemon::trust::WorkspaceTrust;
use crate::error::{CallwakeError, Result};
use crate::install::{
    detect_installed_clients, format_install_run_report, resolve_home_dir, run_install_full,
    InstallOptions, InstallRunReport,
};
use crate::lsp::java;
use crate::lsp::untrusted::check_trust;
use crate::lsp::uri::display_path;
use crate::tools::sources::languages_in;
use crate::update::{
    curl_command, extract_archive, run_tool, sha256_hex, stop_daemon_and_wait, TempWorkspace,
};

/// Overrides the directory that servers are installed to.
pub const TOOLS_DIR_ENV: &str = "CALLWAKE_TOOLS_DIR";

const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(1800);
const START_TIMEOUT: Duration = Duration::from_secs(30);

/// Names the installed version, in the directory of a server.
const VERSION_FILE: &str = "callwake-version.txt";

/// A server that is installed from an archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Archive {
    id: &'static str,
    version: &'static str,
    url: &'static str,
    sha256: &'static str,
    megabytes: u32,
}

/// Returns the archive with the server `id` for a system.
fn archive(id: &str, os: &str, arch: &str) -> Option<Archive> {
    let clangd = |url, sha256, megabytes| Archive {
        id: "clangd",
        version: "23.1.0",
        url,
        sha256,
        megabytes,
    };
    match (id, os, arch) {
        // It also runs on ARM, where Windows translates it.
        ("clangd", "windows", _) => Some(clangd(
            "https://github.com/clangd/clangd/releases/download/23.1.0/clangd-windows-23.1.0.zip",
            "23412a240756a162e7b98a282f36aa2a23a88db5ce16a0cbc4fef7253768c810",
            28,
        )),
        // Contains the programs for both architectures.
        ("clangd", "macos", _) => Some(clangd(
            "https://github.com/clangd/clangd/releases/download/23.1.0/clangd-mac-23.1.0.zip",
            "1082e6638223b785ca2daf0939f13afcd0bb95c84ee9a4bbaff4745365159253",
            95,
        )),
        ("clangd", "linux", "x86_64") => Some(clangd(
            "https://github.com/clangd/clangd/releases/download/23.1.0/clangd-linux-23.1.0.zip",
            "e53b1a96196095faedb7642cf64964f7fb9ad4a0c1f00dd2c172a3d9dcbafdfd",
            112,
        )),
        // One archive with everything, because it is written in Java.
        ("jdtls", _, _) => Some(Archive {
            id: "jdtls",
            version: "1.64.0",
            url: "https://download.eclipse.org/jdtls/milestones/1.64.0/\
                  jdt-language-server-1.64.0-202612071418.tar.gz",
            sha256: "3621cbc4649c676873676bfde8bcf07bf3ed08da19e04bd98ab8aff5debdf6fd",
            megabytes: 48,
        }),
        _ => None,
    }
}

/// Returns the directory that servers are installed to.
fn tools_dir() -> Option<PathBuf> {
    let absolute = |dir: PathBuf| Some(dir).filter(|dir| dir.is_absolute());
    match env::var_os(TOOLS_DIR_ENV).filter(|dir| !dir.is_empty()) {
        Some(dir) => absolute(dir.into()),
        None => {
            absolute(resolve_home_dir(None).ok()?).map(|home| home.join(".callwake").join("tools"))
        }
    }
}

/// Returns the directories with the programs that were installed by `callwake setup`.
pub fn installed_dirs() -> Vec<PathBuf> {
    let Some(tools) = tools_dir() else {
        return Vec::new();
    };
    ["clangd", "jdtls"]
        .iter()
        .map(|id| tools.join(id).join("bin"))
        .filter(|dir| dir.is_dir())
        .collect()
}

#[derive(Debug, Clone, Default)]
pub struct SetupOptions {
    /// Directory with one or more projects. Without it, the current one counts, unless it
    /// contains everything that the user has.
    pub dir: Option<PathBuf>,
    /// Do everything that is listed without asking.
    pub yes: bool,
    pub dry_run: bool,
    /// Add the directory to `trusted_workspaces`.
    pub trust: bool,
    pub no_clients: bool,
    pub home: Option<PathBuf>,
}

/// How to get a server.
#[derive(Debug, PartialEq, Eq)]
enum Source {
    Archive(Archive),
    /// Its usual installer.
    Command {
        program: PathBuf,
        line: String,
    },
    /// The user has to do something first.
    Manual(String),
}

/// What the files in one language need.
struct Need {
    language: Language,
    files: usize,
    /// Directory that decides which server is used.
    root: PathBuf,
    state: State,
}

enum State {
    Ready {
        server: String,
        path: PathBuf,
    },
    /// There is a server, but it does not start for this project.
    Untrusted,
    Missing {
        preset: &'static ServerPreset,
        source: Source,
    },
    /// Something is wrong that no installation would change.
    Broken(String),
}

pub async fn run_setup(opts: &SetupOptions) -> Result<()> {
    let dir = match &opts.dir {
        Some(dir) => Some(fs::canonicalize(dir)?),
        None => project_dir(!opts.dry_run)?,
    };
    let shown = dir.as_deref().map(display_path).unwrap_or_default();
    let global = load_user_config()?;
    let find = |global: &GlobalConfig| {
        let needs = dir.as_deref().map(|dir| find_needs(dir, global));
        needs.unwrap_or_default()
    };
    let needs = find(&global);
    if dir.is_none() {
        println!(
            "For the languages of your projects, run callwake setup again in their directory."
        );
    } else {
        println!("Source files in {shown}:");
        if needs.is_empty() {
            println!("  none in a language that callwake supports");
        }
    }
    for need in &needs {
        println!("  {}", describe(need));
    }

    let clients = if opts.no_clients {
        None
    } else {
        Some(client_options(opts.home.as_deref())?)
    };
    let changes = match &clients {
        Some(clients) => client_changes(clients)?,
        None => Vec::new(),
    };
    let wants_trust = needs.iter().any(|need| {
        runs_builds(need.language) && !WorkspaceTrust::new(&need.root, &global).is_trusted()
    });
    let steps = steps(&needs, &changes);
    if steps.is_empty() {
        println!("\nNothing to install or configure.");
    } else {
        println!("\nTo do:");
        for step in &steps {
            println!("  - {step}");
        }
    }
    if opts.dry_run {
        if wants_trust {
            println!("\n{}", trust_hint(&shown));
        }
        println!("\nNothing was changed (--dry-run).");
        return Ok(());
    }
    if !steps.is_empty() {
        if !opts.yes && !confirm("\nGo ahead?")? {
            println!("Nothing was changed. Use --yes to go ahead without being asked.");
            return Ok(());
        }
        install_missing(&needs).await;
        if let Some(clients) = clients.filter(|_| !changes.is_empty()) {
            let report = run_install_full(&clients)?;
            println!("\n{}", format_install_run_report(&report, false));
        }
    }
    if wants_trust {
        // Never part of `--yes`: it lets programs of others run.
        println!("\n{}", trust_hint(&shown));
        if opts.trust || confirm("Trust this directory?")? {
            trust(&shown)?;
        }
    }

    println!("\nResult:");
    let global = load_user_config()?;
    let mut is_complete = true;
    for need in find(&global) {
        is_complete &= matches!(need.state, State::Ready { .. });
        println!("  {}", describe(&need));
    }
    if resolve_in_path("callwake").is_none() {
        is_complete = false;
        println!("  callwake itself is not on PATH, so clients cannot start it");
    }
    if is_complete {
        println!("Restart your clients to use callwake.");
    }
    Ok(())
}

/// Returns the current directory. If that has everything of the user or of a disk, it is no place to
/// look for projects or to trust, so they are asked for one, which they can leave out.
fn project_dir(may_ask: bool) -> Result<Option<PathBuf>> {
    let dir = fs::canonicalize(env::current_dir()?)?;
    let home = resolve_home_dir(None).and_then(|home| Ok(fs::canonicalize(home)?));
    if dir.parent().is_some() && !home.is_ok_and(|home| home.starts_with(&dir)) {
        return Ok(Some(dir));
    }
    if !may_ask {
        return Ok(None);
    }
    let answer = ask("Where are your projects? (a directory, or Enter to leave them out)")?;
    // Windows puts quotes around paths that are copied or dropped.
    match answer.trim_matches(['"', '\'', ' ']) {
        "" => Ok(None),
        answer => Ok(Some(fs::canonicalize(dir.join(answer))?)),
    }
}

/// Finds out which languages there are in `dir`, and whether each has a server.
fn find_needs(dir: &Path, global: &GlobalConfig) -> Vec<Need> {
    let needs = languages_in(dir)
        .into_iter()
        .map(|(language, files, file)| {
            let root = resolve_workspace(&file)
                .map_or_else(|_| dir.to_path_buf(), |found| found.manifest_root);
            let state = match search_server(language, &root, global) {
                Err(err) => State::Broken(err.user_message()),
                Ok(ServerSearch::Missing(preset)) => State::Missing {
                    preset,
                    source: source_of(preset),
                },
                Ok(ServerSearch::Found(server)) => match java::missing_java(&server) {
                    Some(problem) => State::Broken(format!("{} {problem}", server.preset_id)),
                    None if check_trust(&server).is_err() => State::Untrusted,
                    None => State::Ready {
                        server: server.preset_id,
                        path: server.executable,
                    },
                },
            };
            Need {
                language,
                files,
                root,
                state,
            }
        });
    needs.collect()
}

fn source_of(preset: &ServerPreset) -> Source {
    let line = preset.install_hint;
    if let Some(archive) = archive(preset.id, env::consts::OS, env::consts::ARCH) {
        return Source::Archive(archive);
    }
    if line.starts_with("https://") {
        return Source::Manual(format!("install {} from {line}", preset.binary_name));
    }
    let Some(name) = line.split(' ').next().filter(|name| *name != "callwake") else {
        return Source::Manual(format!(
            "install {} with the package manager of your system",
            preset.binary_name
        ));
    };
    match resolve_in_path(name) {
        Some(program) => Source::Command {
            program,
            line: line.to_string(),
        },
        None => Source::Manual(format!("install {name} first, then run: {line}")),
    }
}

fn describe(need: &Need) -> String {
    let noun = if need.files == 1 { "file" } else { "files" };
    let state = match &need.state {
        State::Ready { server, path } => format!("{server} -> {}", display_path(path)),
        State::Missing { preset, .. } => format!("no language server ({} is missing)", preset.id),
        State::Untrusted => {
            "installed, but not used for projects that are not in trusted_workspaces".to_string()
        }
        State::Broken(problem) => format!("{problem} (in {})", display_path(&need.root)),
    };
    format!(
        "{:<11} {:>6} {noun}: {state}",
        need.language.display_name(),
        need.files
    )
}

/// Lists what is going to happen, and what the user has to do.
fn steps(needs: &[Need], changes: &[String]) -> Vec<String> {
    let installations = needs.iter().filter_map(|need| {
        let State::Missing { preset, source } = &need.state else {
            return None;
        };
        Some(match source {
            Source::Archive(archive) => format!(
                "download {} {} ({} MB) to {}\n    from {}",
                archive.id,
                archive.version,
                archive.megabytes,
                tools_dir().map_or_else(String::new, |dir| display_path(&dir.join(archive.id))),
                archive.url
            ),
            Source::Command { line, .. } => format!("run: {line}"),
            Source::Manual(what) => format!("{} is up to you: {what}", preset.id),
        })
    });
    installations.chain(changes.iter().cloned()).collect()
}

async fn install_missing(needs: &[Need]) {
    for need in needs {
        let State::Missing { preset, source } = &need.state else {
            continue;
        };
        let result = match source {
            Source::Archive(archive) => install_archive(archive).await,
            Source::Command { program, line } => run_installer(program, line).await,
            Source::Manual(_) => continue,
        };
        // The others can still be installed.
        if let Err(err) = result {
            eprintln!(
                "error: {} was not installed: {}",
                preset.id,
                err.user_message()
            );
        }
    }
}

async fn run_installer(program: &Path, line: &str) -> Result<()> {
    println!("\n$ {line}");
    let mut cmd = Command::new(program);
    cmd.args(line.split(' ').skip(1));
    // Projects contain settings for these programs, such as another registry to install from.
    cmd.current_dir(resolve_home_dir(None)?);
    let status = cmd.status().await?;
    if !status.success() {
        return Err(CallwakeError::Update(format!("{line} failed: {status}")));
    }
    Ok(())
}

async fn install_archive(archive: &Archive) -> Result<()> {
    let failed = |problem: String| CallwakeError::Update(problem);
    let tools = tools_dir().ok_or_else(|| failed("there is no home directory".to_string()))?;
    fs::create_dir_all(&tools)?;
    // On the same drive, so that the result can be moved to its place.
    let work = TempWorkspace::create_in(&tools)?;
    let name = archive.url.rsplit('/').next().unwrap_or(archive.id);
    let file = work.path().join(name);
    println!(
        "\nDownloading {} {} ({} MB)...",
        archive.id, archive.version, archive.megabytes
    );
    let mut cmd = curl_command(DOWNLOAD_TIMEOUT);
    cmd.arg("-o").arg(&file).arg(archive.url);
    run_tool(cmd, "the download", DOWNLOAD_TIMEOUT)
        .await
        .map_err(|err| failed(format!("could not download {name} ({err})")))?;
    let digest = verify(archive, &fs::read(&file)?)?;
    println!("Verified SHA-256 checksum ({digest}).");

    let extracted = work.path().join("extract");
    fs::create_dir(&extracted)?;
    extract_archive(&file, &extracted).await?;
    let new = server_dir(&extracted)
        .ok_or_else(|| failed(format!("{name} does not contain what was expected")))?;
    if archive.id == "clangd" {
        let mut cmd = Command::new(new.join("bin").join("clangd"));
        cmd.arg("--version");
        run_tool(cmd, "clangd", START_TIMEOUT)
            .await
            .map_err(|err| failed(format!("it does not run on this system ({err})")))?;
    }
    fs::write(new.join(VERSION_FILE), archive.version)?;

    let target = tools.join(archive.id);
    if target.exists() {
        // Programs in use cannot be replaced on Windows.
        stop_daemon_and_wait().await;
        fs::rename(&target, work.path().join("old"))?;
    }
    fs::rename(&new, &target)?;
    println!("Installed {} to {}.", archive.id, display_path(&target));
    Ok(())
}

/// Makes sure that `data` is `archive` as it was when this version of Callwake was made.
fn verify(archive: &Archive, data: &[u8]) -> Result<String> {
    let digest = sha256_hex(data);
    if digest == archive.sha256 {
        return Ok(digest);
    }
    Err(CallwakeError::Update(format!(
        "SHA-256 mismatch for {}: expected {}, got {digest}; nothing was installed",
        archive.url, archive.sha256
    )))
}

/// Returns the directory that contains `bin`: `dir`, or the only one in it.
fn server_dir(dir: &Path) -> Option<PathBuf> {
    let has_programs = |dir: &PathBuf| dir.join("bin").is_dir();
    if let Some(dir) = Some(dir.to_path_buf()).filter(has_programs) {
        return Some(dir);
    }
    let mut entries = fs::read_dir(dir).ok()?.flatten();
    let only = entries.next()?.path();
    (entries.next().is_none() && has_programs(&only)).then_some(only)
}

fn client_options(home: Option<&Path>) -> Result<InstallOptions> {
    let home_dir = resolve_home_dir(home)?;
    let targets = detect_installed_clients(&home_dir);
    let mut hooks = targets
        .iter()
        .filter_map(|client| client.hook_path(&home_dir));
    Ok(InstallOptions {
        with_hook: hooks.next().is_some(),
        targets,
        dry_run: false,
        uninstall: false,
        with_rules: true,
        no_shortcut: true,
        home_dir: home.map(Path::to_path_buf),
    })
}

/// Lists the files of clients that would be changed.
fn client_changes(clients: &InstallOptions) -> Result<Vec<String>> {
    let preview = InstallOptions {
        dry_run: true,
        ..clients.clone()
    };
    Ok(changed_files(&run_install_full(&preview)?)
        .into_iter()
        .map(|(what, path)| format!("add {what} to {}", display_path(&path)))
        .collect())
}

fn changed_files(report: &InstallRunReport) -> Vec<(&'static str, PathBuf)> {
    use crate::install::adapters::ConfigAction::Unchanged;
    let mut files = Vec::new();
    for client in &report.clients {
        if client.config_action != Unchanged {
            files.push(("the MCP server", client.config_path.clone()));
        }
        let rules = client.rules_action.as_ref();
        if let (Some(path), Some(action)) = (&client.rules_path, rules) {
            if *action != Unchanged {
                files.push(("a few lines on when to use it", path.clone()));
            }
        }
        if let Some((path, update)) = &client.hook {
            if update.action != Unchanged {
                files.push(("the hooks", path.clone()));
            }
        }
    }
    files
}

/// Tells whether servers for `language` run the build of a project to load it.
fn runs_builds(language: Language) -> bool {
    matches!(
        language,
        Language::Java | Language::Kotlin | Language::CSharp
    )
}

fn trust_hint(dir: &str) -> String {
    format!(
        "Projects in Java, Kotlin and C# are only loaded in directories that you trust, because \
         that runs their\nbuild. Trust all projects in {dir}\nonly if you would also build them. \
         Callwake then also uses the language servers and tests that come\nwith them. To do so \
         later: callwake setup --trust"
    )
}

/// Adds `dir` to the trusted directories of the user.
fn trust(dir: &str) -> Result<()> {
    let path = default_global_config_path()
        .ok_or_else(|| CallwakeError::Config("this user has no home directory".to_string()))?;
    let current = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => String::new(),
        Err(err) => return Err(err.into()),
    };
    let updated = add_trusted_workspace(&current, dir)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&path, updated)?;
    println!(
        "Added {dir} to trusted_workspaces in {}.",
        display_path(&path)
    );
    Ok(())
}

/// Asks the user a question. Without one to ask, the answer is no.
fn confirm(question: &str) -> Result<bool> {
    let answer = ask(&format!("{question} [y/N]"))?;
    Ok(matches!(answer.to_ascii_lowercase().as_str(), "y" | "yes"))
}

/// Returns the answer of the user, which is empty if nobody can give one.
fn ask(question: &str) -> Result<String> {
    let mut answer = String::new();
    if io::stdin().is_terminal() {
        print!("{question} ");
        io::stdout().flush()?;
        io::stdin().read_line(&mut answer)?;
    }
    Ok(answer.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::registry::{parse_global_config, BUILTIN_PRESETS};

    #[test]
    fn archives_come_from_their_makers_with_a_checksum() {
        let systems = [
            ("windows", "x86_64"),
            ("windows", "aarch64"),
            ("macos", "x86_64"),
            ("macos", "aarch64"),
            ("linux", "x86_64"),
        ];
        for (os, arch) in systems {
            for id in ["clangd", "jdtls"] {
                let archive = archive(id, os, arch).unwrap();
                assert_eq!(archive.id, id);
                let is_official = archive
                    .url
                    .starts_with("https://github.com/clangd/clangd/releases/download/")
                    || archive
                        .url
                        .starts_with("https://download.eclipse.org/jdtls/");
                assert!(is_official, "{}", archive.url);
                assert!(archive.url.contains(archive.version), "{}", archive.url);
                assert!(!archive.url.contains(' '), "{}", archive.url);
                let is_digest = |c: char| c.is_ascii_digit() || ('a'..='f').contains(&c);
                assert!(archive.sha256.len() == 64 && archive.sha256.chars().all(is_digest));
            }
        }
        assert_eq!(archive("clangd", "linux", "aarch64"), None);
        assert!(archive("jdtls", "linux", "aarch64").is_some());
        assert_eq!(archive("gopls", "linux", "x86_64"), None);
    }

    #[test]
    fn other_archives_than_the_known_ones_are_refused() {
        let archive = Archive {
            sha256: "2c26b46b68ffc68ff99b453c1d30413413422d706483bfa0f98a5e886266e7ae",
            ..archive("jdtls", "linux", "x86_64").unwrap()
        };
        assert_eq!(verify(&archive, b"foo").unwrap(), archive.sha256);
        let err = verify(&archive, b"bar").unwrap_err().to_string();
        assert!(err.contains("nothing was installed"), "{err}");
    }

    #[test]
    fn every_server_can_be_installed_or_is_explained() {
        for preset in BUILTIN_PRESETS {
            match source_of(preset) {
                Source::Archive(archive) => assert_eq!(archive.id, preset.id),
                Source::Command { line, .. } => assert_eq!(line, preset.install_hint),
                Source::Manual(what) => assert!(what.starts_with("install "), "{what}"),
            }
        }
    }

    #[test]
    fn servers_are_found_in_archives_with_and_without_a_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let inner = tmp.path().join("clangd_23.1.0");
        fs::create_dir_all(inner.join("bin")).unwrap();
        assert_eq!(server_dir(tmp.path()), Some(inner.clone()));
        assert_eq!(server_dir(&inner), Some(inner.clone()));
        fs::write(tmp.path().join("other"), "").unwrap();
        assert_eq!(server_dir(tmp.path()), None);
    }

    #[test]
    fn trusting_a_directory_keeps_the_rest_of_the_configuration() {
        let tmp = tempfile::tempdir().unwrap();
        let (a, b) = (tmp.path().join("a"), tmp.path().join("b's"));
        let (a, b) = (display_path(&a), display_path(&b));
        let first = add_trusted_workspace("", &a).unwrap();
        assert_eq!(
            parse_global_config(&first).unwrap().trusted_workspaces,
            [PathBuf::from(&a)]
        );
        let text = format!("# mine\n[presets]\npython = \"pyright\"\n\n{first}");
        let second = add_trusted_workspace(&text, &b).unwrap();
        assert!(second.starts_with("# mine\n[presets]\n"), "{second}");
        let config = parse_global_config(&second).unwrap();
        assert_eq!(
            config.trusted_workspaces,
            [PathBuf::from(a), PathBuf::from(&b)]
        );
        assert_eq!(config.preferred_presets["python"], "pyright");

        let inline = "security = { pass_env = [\"A\"] }\n";
        let config = parse_global_config(&add_trusted_workspace(inline, &b).unwrap()).unwrap();
        assert_eq!(config.trusted_workspaces, [PathBuf::from(&b)]);
        assert_eq!(config.pass_env, ["A"]);
        for broken in ["[security", "[security]\ntrusted_workspaces = 1\n"] {
            assert!(add_trusted_workspace(broken, &b).is_err());
        }
    }

    #[test]
    fn needs_name_the_languages_of_all_projects() {
        let tmp = tempfile::tempdir().unwrap();
        for file in [
            "a/main.go",
            "b/x.js",
            "b/y.ts",
            "c/z.h",
            "c/z.c",
            "c/node_modules/q.py",
        ] {
            let path = tmp.path().join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "").unwrap();
        }
        let needs = find_needs(tmp.path(), &GlobalConfig::default());
        let mut found: Vec<_> = needs
            .iter()
            .map(|need| (need.language.display_name(), need.files))
            .collect();
        found.sort_unstable();
        assert_eq!(found, [("c++", 2), ("go", 1), ("typescript", 2)]);
    }
}
