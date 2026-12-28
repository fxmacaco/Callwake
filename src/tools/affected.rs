//! Finds the tests that a change can break, and runs only those.
//!
//! These are the tests that directly or indirectly import a changed file, see
//! [`crate::tools::dependents`]. Tests are programs of the project, so they only run if the user
//! trusts it. For any other project, the report contains the command.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::task::spawn_blocking;
use tokio::time::timeout;
use toml_edit::DocumentMut;

use crate::daemon::files::read_text_within;
use crate::daemon::logger::{default_log_dir, FileLogger};
use crate::daemon::registry::{load_user_config, tool_command, GlobalConfig, SearchPath};
use crate::daemon::root::{
    cargo_workspace_root, confine_path_in_workspace, resolve_workspace_root, Language,
};
use crate::daemon::trust::WorkspaceTrust;
use crate::error::{CallwakeError, Result};
use crate::ipc::processes::ProcessTree;
use crate::tools::check::describe_files;
use crate::tools::dependents::{find_dependents, project_dir};
use crate::tools::format_path_display;
use crate::tools::path_filter::is_test_file;

/// Time for all tests of a call. Unlike checks, they may take long, which clients that ask for the
/// progress of a call know about.
const RUN_LIMIT: Duration = Duration::from_secs(110);

/// More files than this are not named one by one. All tests of the project run instead.
const MAX_NAMED_FILES: usize = 150;

/// Output kept of each stream. The end is the part that says what went wrong.
const MAX_OUTPUT_BYTES: usize = 512 * 1024;

/// What is shown of the output of failed tests.
const MAX_SHOWN_LINES: usize = 120;
const MAX_SHOWN_CHARS: usize = 6_000;
const MAX_LINE_CHARS: usize = 400;

/// Test files listed in a report.
const MAX_LISTED: usize = 30;

/// A program that runs tests of JavaScript and TypeScript.
struct ScriptRunner {
    name: &'static str,
    args: &'static [&'static str],
    /// It is installed in the project, and `npx` starts it.
    is_package: bool,
}

/// Runners in the order in which they are looked for. A project may have several for a while, when it
/// moves from one of the later ones to one of the first.
const SCRIPT_RUNNERS: [ScriptRunner; 5] = [
    ScriptRunner {
        name: "vitest",
        args: &["run"],
        is_package: true,
    },
    ScriptRunner {
        name: "jest",
        args: &["--runTestsByPath"],
        is_package: true,
    },
    ScriptRunner {
        name: "mocha",
        args: &[],
        is_package: true,
    },
    ScriptRunner {
        name: "bun",
        args: &["test"],
        is_package: false,
    },
    ScriptRunner {
        name: "node",
        args: &["--test"],
        is_package: false,
    },
];

/// The tests that a change can break.
#[derive(Debug, Default, Serialize)]
pub struct AffectedTests {
    /// The files that were asked about.
    pub changed: Vec<String>,
    /// Files with tests that depend on them, the closest first.
    pub test_files: Vec<String>,
    /// Commands that together run all of these tests.
    pub runs: Vec<TestRun>,
    /// Tests that no command is known for, and other things that are missing here.
    pub notes: Vec<String>,
}

/// One command that runs tests, and its result.
#[derive(Debug, Serialize)]
pub struct TestRun {
    /// Directory to run it in.
    pub dir: String,
    pub command: String,
    pub outcome: TestOutcome,
    /// Why there is no result.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub duration_ms: u64,
    /// The failures, or the last lines if there are none.
    pub output: String,
    #[serde(skip)]
    plan: Plan,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TestOutcome {
    Passed,
    Failed,
    NotRun,
}

/// How to run some tests.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Plan {
    dir: PathBuf,
    /// Selects the program among the tools for this language.
    program: &'static str,
    is_package: bool,
    args: Vec<String>,
}

impl Plan {
    fn new(dir: &Path, program: &'static str, args: &[&str]) -> Self {
        Self {
            dir: dir.to_path_buf(),
            program,
            is_package: false,
            args: args.iter().map(ToString::to_string).collect(),
        }
    }

    /// Returns the command for a shell.
    fn command_line(&self, targets: &[String]) -> String {
        let launcher = if self.is_package { "npx " } else { "" };
        let args = self.args.iter().chain(targets).map(|arg| {
            let is_plain = |c: char| c.is_alphanumeric() || "-_./:=@".contains(c);
            if arg.chars().all(is_plain) {
                arg.clone()
            } else {
                format!("\"{arg}\"")
            }
        });
        let args: Vec<String> = args.collect();
        format!("{launcher}{} {}", self.program, args.join(" "))
            .trim_end()
            .to_string()
    }
}

/// Finds the tests that depend on `files`, some of which may be gone, and runs them if `run` is set.
pub async fn execute_tests(files: &[PathBuf], run: bool) -> Result<AffectedTests> {
    let cwd = std::env::current_dir()?;
    let files = files.to_vec();
    let find = move || find_tests(&cwd, &files);
    let mut found = spawn_blocking(find).await.map_err(std::io::Error::from)??;
    if run {
        let global = load_user_config()?;
        let started = Instant::now();
        for test in &mut found.runs {
            let left = RUN_LIMIT.saturating_sub(started.elapsed());
            test.run(&global, left).await;
        }
    }
    Ok(found)
}

fn find_tests(cwd: &Path, files: &[PathBuf]) -> Result<AffectedTests> {
    let root = resolve_workspace_root(cwd)?;
    if files.is_empty() {
        return Err(CallwakeError::Protocol(
            "name the files that were changed".to_string(),
        ));
    }
    let mut changed = Vec::new();
    for file in files {
        Language::from_path(file)?;
        changed.push(confine_maybe_gone(file, cwd, &root)?);
    }
    let found = find_dependents(&root, &changed);
    let display = |path: &Path| format_path_display(path, Some(cwd));

    let mut tests = AffectedTests {
        changed: changed.iter().map(|file| display(file)).collect(),
        ..AffectedTests::default()
    };
    let mut plans: BTreeMap<Plan, Vec<String>> = BTreeMap::new();
    let mut without_runner = Vec::new();
    let affected = changed.iter().filter(|file| file.is_file());
    for file in affected.chain(&found.files) {
        let Ok(language) = Language::from_path(file) else {
            continue;
        };
        match plan_for(file, language, &root) {
            Planned::NoTest => {}
            Planned::NoRunner => {
                tests.test_files.push(display(file));
                without_runner.push(display(file));
            }
            Planned::Run(plan, target) => {
                tests.test_files.push(display(file));
                let targets = plans.entry(plan).or_default();
                if !targets.contains(&target) {
                    targets.push(target);
                }
            }
        }
    }
    tests.runs = plans
        .into_iter()
        .map(|(plan, targets)| TestRun::new(plan, targets, cwd))
        .collect();
    if !without_runner.is_empty() {
        tests.notes.push(format!(
            "no command is known for {}",
            shorten_list(&without_runner)
        ));
    }
    if found.truncated {
        tests
            .notes
            .push("the project has too many files to look at all of them".to_string());
    }
    Ok(tests)
}

/// Confines `file` to the workspace, even if it does not exist any more.
fn confine_maybe_gone(file: &Path, cwd: &Path, root: &Path) -> Result<PathBuf> {
    let confined = confine_path_in_workspace(file, cwd, root);
    let (Err(CallwakeError::FileNotFound(_)), Some(name)) = (&confined, file.file_name()) else {
        return confined;
    };
    let dir = file.parent().filter(|dir| !dir.as_os_str().is_empty());
    let dir = confine_path_in_workspace(dir.unwrap_or(Path::new(".")), cwd, root);
    dir.map(|dir| dir.join(name)).or(confined)
}

enum Planned {
    /// The file has no tests of its own.
    NoTest,
    NoRunner,
    /// Run this with the given argument.
    Run(Plan, String),
}

fn plan_for(file: &Path, language: Language, root: &Path) -> Planned {
    let name = file.file_name().unwrap_or_default().to_string_lossy();
    let is_test = is_test_file(&name.to_ascii_lowercase());
    let below = |dir: &Path| {
        let path = file.strip_prefix(dir).unwrap_or(file);
        path.to_string_lossy().replace('\\', "/")
    };
    match language {
        Language::TypeScript | Language::JavaScript => {
            let in_dir = |name: &str| {
                let dirs = file.ancestors().skip(1);
                let mut dirs = dirs.take_while(|dir| dir.starts_with(root));
                dirs.any(|dir| dir.file_name().is_some_and(|dir| dir == name))
            };
            let (dir, runner) = match script_runner(file, root) {
                Some(found) => found,
                None if is_test => return Planned::NoRunner,
                None => return Planned::NoTest,
            };
            let is_test = is_test
                || match runner.name {
                    "jest" => in_dir("__tests__"),
                    "node" | "mocha" => in_dir("test"),
                    _ => false,
                };
            if !is_test {
                return Planned::NoTest;
            }
            let plan = Plan {
                is_package: runner.is_package,
                ..Plan::new(&dir, runner.name, runner.args)
            };
            let target = below(&dir);
            Planned::Run(plan, target)
        }
        Language::Python if is_test && name != "conftest.py" => {
            let dir = closest_with(
                file,
                root,
                &["pytest.ini", "pyproject.toml", "tox.ini", "setup.cfg"],
            );
            let dir = dir.unwrap_or_else(|| project_dir(file, root));
            Planned::Run(
                Plan::new(&dir, "pytest", &["-q", "--tb=short"]),
                below(&dir),
            )
        }
        Language::Go if is_test => match closest_with(file, root, &["go.mod"]) {
            Some(dir) => {
                let package = file.parent().unwrap_or(file).strip_prefix(&dir);
                let package = package.unwrap_or(Path::new("")).to_string_lossy();
                let target = format!("./{}", package.replace('\\', "/"));
                Planned::Run(Plan::new(&dir, "go", &["test"]), target)
            }
            None => Planned::NoRunner,
        },
        // Tests are among the code that they test, so Cargo has to find them.
        Language::Rust => {
            let package = file.ancestors().skip(1).find_map(|dir| {
                let is_inside = dir.starts_with(root);
                let manifest = read_text_within(root, &dir.join("Cargo.toml"));
                let manifest = manifest.ok().filter(|_| is_inside)?;
                let manifest = manifest.parse::<DocumentMut>().ok()?;
                let name = manifest.get("package")?.get("name")?.as_str()?;
                Some((dir, name.to_string()))
            });
            match package {
                Some((dir, name)) => {
                    let plan = Plan::new(&cargo_workspace_root(dir), "cargo", &["test"]);
                    Planned::Run(plan, format!("-p {name}"))
                }
                None => Planned::NoTest,
            }
        }
        Language::Java => {
            let stem = name.trim_end_matches(".java");
            if stem.ends_with("Test") || stem.ends_with("Tests") {
                Planned::NoRunner
            } else {
                Planned::NoTest
            }
        }
        Language::Python | Language::Go | Language::C | Language::Cpp => Planned::NoTest,
    }
}

/// Returns the closest directory around `file` that contains one of `names`.
fn closest_with(file: &Path, root: &Path, names: &[&str]) -> Option<PathBuf> {
    let dirs = file.ancestors().skip(1);
    let mut dirs = dirs.take_while(|dir| dir.starts_with(root));
    let found = dirs.find(|dir| names.iter().any(|name| dir.join(name).is_file()));
    found.map(Path::to_path_buf)
}

/// Returns what runs the tests of the closest package around `file` that mentions any runner.
fn script_runner(file: &Path, root: &Path) -> Option<(PathBuf, &'static ScriptRunner)> {
    let dirs = file.ancestors().skip(1);
    let mut dirs = dirs.take_while(|dir| dir.starts_with(root));
    dirs.find_map(|dir| {
        let manifest = read_text_within(root, &dir.join("package.json")).ok()?;
        let manifest: Value = serde_json::from_str(&manifest).ok()?;
        let script = manifest["scripts"]["test"].as_str().unwrap_or_default();
        let has_config = |name: &str| {
            let endings = ["ts", "mts", "js", "mjs", "cjs", "json"];
            let mut files = endings.iter().map(|end| format!("{name}.config.{end}"));
            files.any(|file| dir.join(file).is_file())
        };
        let runner = SCRIPT_RUNNERS.iter().find(|runner| {
            let name = runner.name;
            if !runner.is_package {
                let start = format!("{name} {}", runner.args[0]);
                return script.contains(&start);
            }
            ["dependencies", "devDependencies"]
                .iter()
                .any(|kind| manifest[kind].get(name).is_some())
                || script.split_whitespace().any(|word| word == name)
                || has_config(name)
        });
        runner.map(|runner| (dir.to_path_buf(), runner))
    })
}

impl TestRun {
    fn new(mut plan: Plan, targets: Vec<String>, cwd: &Path) -> Self {
        // Cargo and Go build what they are told to, and name packages instead of files.
        let targets = if targets.len() > MAX_NAMED_FILES {
            match plan.program {
                "jest" => plan.args.clear(),
                "go" => plan.args.push("./...".to_string()),
                "cargo" => plan.args.push("--workspace".to_string()),
                _ => {}
            }
            Vec::new()
        } else if plan.program == "cargo" {
            let packages = targets.iter().flat_map(|target| target.split(' '));
            packages.map(str::to_string).collect()
        } else {
            targets
        };
        let command = plan.command_line(&targets);
        plan.args.extend(targets);
        Self {
            dir: if is_same_dir(&plan.dir, cwd) {
                ".".to_string()
            } else {
                format_path_display(&plan.dir, Some(cwd))
            },
            command,
            outcome: TestOutcome::NotRun,
            reason: None,
            duration_ms: 0,
            output: String::new(),
            plan,
        }
    }

    async fn run(&mut self, global: &GlobalConfig, limit: Duration) {
        let started = Instant::now();
        match run_plan(&self.plan, global, limit).await {
            Ok((success, output)) => {
                self.outcome = if success {
                    TestOutcome::Passed
                } else {
                    TestOutcome::Failed
                };
                self.output = condense(&output, success);
            }
            Err(reason) => self.reason = Some(reason),
        }
        let duration = started.elapsed().as_millis();
        self.duration_ms = u64::try_from(duration).unwrap_or(u64::MAX);
    }
}

/// Runs tests and returns whether they passed, with what they printed. The error is the reason why
/// there is no result.
async fn run_plan(
    plan: &Plan,
    global: &GlobalConfig,
    limit: Duration,
) -> std::result::Result<(bool, String), String> {
    if !WorkspaceTrust::new(&plan.dir, global).is_trusted() {
        return Err(
            "tests are programs of the project, which only run here once it is in \
             trusted_workspaces of the global configuration"
                .to_string(),
        );
    }
    if limit.is_zero() {
        return Err("the tests before took too long".to_string());
    }
    let language = match plan.program {
        "pytest" => Language::Python,
        "cargo" => Language::Rust,
        "go" => Language::Go,
        _ => Language::TypeScript,
    };
    let search = SearchPath::from_env(None);
    let tool = tool_command(plan.program, language, &plan.dir, global, &search);
    let tool = tool.ok_or_else(|| format!("{} is not installed", plan.program))?;
    // Unlike a server, they get all variables, like in the terminal of the user.
    let mut command = Command::new(tool.get_program());
    command
        .args(&plan.args)
        .current_dir(&plan.dir)
        .env("CI", "1")
        .env("NO_COLOR", "1")
        .env("CARGO_TERM_COLOR", "never")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let logger = FileLogger::new(default_log_dir());
    let failed = |err: std::io::Error| format!("{} cannot be started: {err}", plan.program);
    let (mut child, tree) = ProcessTree::spawn(&mut command, &logger).map_err(failed)?;
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    let work = async { tokio::join!(read_end(stdout), read_end(stderr), child.wait()) };
    let result = timeout(limit, work).await;
    // Servers that a test has started, for example.
    tree.end().await;
    let Ok((stdout, stderr, status)) = result else {
        let _ = child.kill().await;
        return Err(format!("no result within {} s", limit.as_secs()));
    };
    let status = status.map_err(failed)?;
    Ok((status.success(), format!("{stdout}\n{stderr}")))
}

/// Reads everything, and returns the last part of it.
async fn read_end(stream: Option<impl AsyncRead + Unpin>) -> String {
    let Some(mut stream) = stream else {
        return String::new();
    };
    let mut kept = Vec::new();
    let mut chunk = vec![0; 64 * 1024];
    while let Ok(count) = stream.read(&mut chunk).await {
        if count == 0 {
            break;
        }
        kept.extend_from_slice(&chunk[..count]);
        if kept.len() > 2 * MAX_OUTPUT_BYTES {
            kept.drain(..kept.len() - MAX_OUTPUT_BYTES);
        }
    }
    String::from_utf8_lossy(&kept).into_owned()
}

/// Returns the part of `output` that tells what went wrong, or how much was fine.
fn condense(output: &str, success: bool) -> String {
    let output = without_escapes(output);
    let lines = output.lines().map(|line| {
        // Progress that is written over itself.
        let line = line.trim_end();
        let line = line.rsplit('\r').next().unwrap_or(line);
        match line.char_indices().nth(MAX_LINE_CHARS) {
            Some((end, _)) => format!("{}...", &line[..end]),
            None => line.to_string(),
        }
    });
    let lines: Vec<String> = lines
        .filter(|line| !line.trim().is_empty() && !is_about_success(line.trim()))
        .collect();
    if success {
        return lines[lines.len().saturating_sub(3)..].join("\n");
    }
    // The first failures explain the others, and the end sums up.
    let fits = |count: usize| {
        let (head, tail) = (count - count / 3, count / 3);
        let shown = lines[..head].iter().chain(&lines[lines.len() - tail..]);
        shown.map(|line| line.len() + 1).sum::<usize>() <= MAX_SHOWN_CHARS
    };
    let mut count = lines.len().min(MAX_SHOWN_LINES);
    while count > 1 && !fits(count) {
        count -= 1;
    }
    if count == lines.len() {
        return lines.join("\n");
    }
    let (head, tail) = (count - count / 3, count / 3);
    let left_out = format!("... {} lines left out ...", lines.len() - count);
    let head = lines[..head].iter().map(String::as_str);
    let tail = lines[lines.len() - tail..].iter().map(String::as_str);
    let shown = head.chain([left_out.as_str()]).chain(tail);
    shown.collect::<Vec<_>>().join("\n")
}

/// Tells whether a runner says with `line` that a single test passed, or that it has begun.
fn is_about_success(line: &str) -> bool {
    const STARTS: &[&str] = &[
        "\u{2713}",
        "\u{2714}",
        "\u{221a}",
        "PASS ",
        "ok ",
        "ok\t",
        "--- PASS",
        "=== RUN",
        "=== PAUSE",
        "=== CONT",
        "Compiling ",
        "Finished ",
        "Running ",
        "Doc-tests ",
    ];
    STARTS.iter().any(|start| line.starts_with(start))
        || (line.starts_with("test ") && line.ends_with("... ok"))
}

/// Removes the sequences that color text in a terminal.
fn without_escapes(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            plain.push(c);
        } else if chars.next() == Some('[') {
            // Ends with a letter.
            chars.by_ref().find(char::is_ascii_alphabetic);
        }
    }
    plain
}

fn is_same_dir(a: &Path, b: &Path) -> bool {
    // The current directory may be in another notation.
    std::fs::canonicalize(b).is_ok_and(|b| a == b)
}

fn shorten_list(names: &[String]) -> String {
    let count = names.len().min(MAX_LISTED);
    let mut list = names[..count].join(", ");
    if names.len() > count {
        list.push_str(&format!(" and {} more", names.len() - count));
    }
    list
}

impl AffectedTests {
    /// Returns the outcome of all runs together: the worst one.
    pub fn outcome(&self) -> TestOutcome {
        let is = |outcome| self.runs.iter().any(|run| run.outcome == outcome);
        if is(TestOutcome::Failed) {
            TestOutcome::Failed
        } else if is(TestOutcome::NotRun) || self.runs.is_empty() {
            TestOutcome::NotRun
        } else {
            TestOutcome::Passed
        }
    }
}

/// Formats the report. The last line states the outcome.
pub fn format_tests_text(tests: &AffectedTests, run: bool) -> String {
    let changed = shorten_list(&tests.changed);
    let mut lines = Vec::new();
    if tests.test_files.is_empty() {
        lines.push(format!("No tests depend on {changed}."));
        lines.extend(tests.notes.iter().map(|note| format!("[note: {note}]")));
        lines.push("[status: no tests]".to_string());
        return lines.join("\n");
    }
    let is_rust =
        tests.runs.iter().all(|run| run.plan.program == "cargo") && !tests.runs.is_empty();
    if !run && !is_rust {
        lines.push(format!("Tests that depend on {changed}:"));
        let files = tests.test_files.iter().take(MAX_LISTED);
        lines.extend(files.map(|file| format!("  {file}")));
        if tests.test_files.len() > MAX_LISTED {
            let more = tests.test_files.len() - MAX_LISTED;
            lines.push(format!("  ...and {more} more"));
        }
    }
    for test in &tests.runs {
        let place = match test.dir.as_str() {
            "." => String::new(),
            dir => format!(" (in {dir})"),
        };
        let command = &test.command;
        let seconds = Duration::from_millis(test.duration_ms).as_secs_f64();
        lines.push(match (test.outcome, &test.reason) {
            (TestOutcome::Passed, _) => format!("Passed in {seconds:.1} s: {command}{place}"),
            (TestOutcome::Failed, _) => format!("FAILED in {seconds:.1} s: {command}{place}"),
            (TestOutcome::NotRun, Some(reason)) => {
                format!("Not run: {command}{place}\n  {reason}")
            }
            (TestOutcome::NotRun, None) => format!("Run: {command}{place}"),
        });
        if !test.output.is_empty() {
            lines.push(test.output.clone());
        }
    }
    lines.extend(tests.notes.iter().map(|note| format!("[note: {note}]")));
    let status = match tests.outcome() {
        TestOutcome::Passed => "passed",
        TestOutcome::Failed => "failed",
        TestOutcome::NotRun => "not run",
    };
    let extent = if is_rust {
        "the packages that depend on it".to_string()
    } else {
        describe_files(tests.test_files.len())
    };
    lines.push(format!(
        "[status: {status} | {extent}, for changes in {changed}]"
    ));
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// Creates the files, and returns the commands for changes in `changed`.
    fn commands(files: &[(&str, &str)], changed: &str) -> (Vec<String>, AffectedTests) {
        let tmp = tempfile::tempdir().unwrap();
        for (name, text) in files {
            let path = tmp.path().join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        let cwd = fs::canonicalize(tmp.path()).unwrap();
        let found = find_tests(&cwd, &[PathBuf::from(changed)]).unwrap();
        let commands = found.runs.iter().map(|run| {
            let dir = run.plan.dir.strip_prefix(&cwd).unwrap().to_string_lossy();
            format!("{dir}> {}", run.command)
        });
        (commands.collect(), found)
    }

    #[test]
    fn script_tests_run_with_the_runner_of_their_package() {
        let files = [
            (
                "package.json",
                r#"{ "devDependencies": { "vitest": "4" } }"#,
            ),
            ("src/price.ts", "export const price = 1;"),
            ("src/cart.ts", "import './price';"),
            ("src/cart.test.ts", "import './cart';"),
            ("src/a (b).spec.ts", "import './price';"),
            ("src/other.test.ts", "export {};"),
            (
                "old/package.json",
                r#"{ "scripts": { "test": "node --test" } }"#,
            ),
            ("old/test/price.js", "require('../../src/price')"),
        ];
        let (found, tests) = commands(&files, "src/price.ts");
        assert_eq!(
            found,
            [
                "> npx vitest run \"src/a (b).spec.ts\" src/cart.test.ts",
                "old> node --test test/price.js"
            ]
        );
        assert_eq!(tests.test_files.len(), 3);
        // A test that was changed itself, and one of a file that is gone.
        let (found, _) = commands(&files, "src/other.test.ts");
        assert_eq!(found, ["> npx vitest run src/other.test.ts"]);
        let gone = [files[0], ("a.test.ts", "import './gone';")];
        let (found, _) = commands(&gone, "gone.ts");
        assert_eq!(found, ["> npx vitest run a.test.ts"]);
    }

    #[test]
    fn unknown_runners_are_mentioned() {
        let files = [
            ("package.json", "{}"),
            ("a.ts", "export {};"),
            ("a.test.ts", "import './a';"),
        ];
        let (found, tests) = commands(&files, "a.ts");
        assert!(found.is_empty());
        assert_eq!(tests.notes, ["no command is known for a.test.ts"]);
        let text = format_tests_text(&tests, true);
        assert!(text.contains("[status: not run | 1 file"), "{text}");
    }

    #[test]
    fn other_languages_have_one_runner() {
        let files = [
            ("pyproject.toml", ""),
            ("app/price.py", ""),
            ("tests/conftest.py", "import app.price"),
            ("tests/test_price.py", ""),
        ];
        let (found, _) = commands(&files, "app/price.py");
        assert_eq!(found, ["> pytest -q --tb=short tests/test_price.py"]);

        let files = [
            ("go.mod", "module shop\n"),
            ("price/price.go", "package price"),
            ("price/price_test.go", "package price"),
            ("cart/cart.go", "package cart\nimport \"shop/price\"\n"),
            ("cart/a_test.go", "package cart"),
            ("cart/b_test.go", "package cart"),
        ];
        let (found, _) = commands(&files, "price/price.go");
        assert_eq!(found, ["> go test ./price ./cart"]);

        let files = [
            ("Cargo.toml", "[workspace]\nmembers = [\"a\", \"b\"]\n"),
            ("a/Cargo.toml", "[package]\nname = \"a\"\n"),
            ("a/src/lib.rs", ""),
            (
                "b/Cargo.toml",
                "[package]\nname = \"b\"\n[dependencies]\na = { path = \"../a\" }\n",
            ),
            ("b/src/lib.rs", ""),
        ];
        let (found, tests) = commands(&files, "a/src/lib.rs");
        assert_eq!(found, ["> cargo test -p a -p b"]);
        let text = format_tests_text(&tests, false);
        assert!(text.starts_with("Run: cargo test -p a -p b"), "{text}");
        let (found, _) = commands(&files, "b/src/lib.rs");
        assert_eq!(found, ["> cargo test -p b"]);
    }

    #[test]
    fn code_without_tests_is_told_apart() {
        let files = [("tsconfig.json", "{}"), ("a.ts", "export {};")];
        let (_, tests) = commands(&files, "a.ts");
        let text = format_tests_text(&tests, false);
        assert_eq!(text, "No tests depend on a.ts.\n[status: no tests]");
    }

    #[test]
    fn output_is_cut_to_the_failures() {
        let output = "\u{1b}[32m\u{2713} fine\u{1b}[0m\n\n  \u{2713} fine too\nFAIL a.test.ts\n  \
                      expected 1 to be 2\ntest a ... ok\n 1 failed\n";
        assert_eq!(
            condense(output, false),
            "FAIL a.test.ts\n  expected 1 to be 2\n 1 failed"
        );
        let long: String = (0..1000).map(|line| format!("line {line}\n")).collect();
        let short = condense(&long, false);
        assert!(short.starts_with("line 0\nline 1\n"), "{short}");
        assert!(short.contains("\n... 880 lines left out ...\n"), "{short}");
        assert!(short.ends_with("line 999"), "{short}");
        assert_eq!(condense(&long, true), "line 997\nline 998\nline 999");
        let wide = "x".repeat(100_000);
        assert!(condense(&wide, false).len() < 1_000);
        assert_eq!(condense("", false), "");
    }

    #[tokio::test]
    async fn nothing_runs_in_projects_that_are_not_trusted() {
        let tmp = tempfile::tempdir().unwrap();
        let plan = Plan::new(tmp.path(), "node", &["--version"]);
        let limit = Duration::from_secs(20);
        let reason = run_plan(&plan, &GlobalConfig::default(), limit).await;
        assert!(reason.unwrap_err().contains("trusted_workspaces"));
        let global = GlobalConfig {
            trusted_workspaces: vec![fs::canonicalize(tmp.path()).unwrap()],
            ..GlobalConfig::default()
        };
        let (success, output) = run_plan(
            &Plan::new(tmp.path(), "cargo", &["--version"]),
            &global,
            limit,
        )
        .await
        .unwrap();
        assert!(success);
        assert!(output.starts_with("cargo "), "{output}");
    }
}
