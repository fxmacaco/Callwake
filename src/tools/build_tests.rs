//! Tests of languages that need a build first: Java with Gradle or Maven, and C and C++ with CMake.
//!
//! Everything here is learned from files, because the tools themselves are allowed to run programs of
//! the project. That only happens when the tests run, and only in trusted projects.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::Deserialize;

use crate::daemon::files::{read_file, read_text_within};
use crate::daemon::root::confine_path_to_workspace;
use crate::lsp::clangd::compile_commands_of;
use crate::lsp::uri::display_path;

/// Large projects have some hundred bytes for each of their files.
const MAX_COMMANDS_BYTES: u64 = 256 * 1024 * 1024;

/// Entries looked at in a build directory.
const MAX_BUILD_ENTRIES: usize = 50_000;

/// Files with failures that are read after a run.
const MAX_REPORTS: usize = 2_000;

/// Longest message of a failed assertion that is shown.
const MAX_MESSAGE_CHARS: usize = 300;

/// How to run a class with tests.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct JavaTest {
    /// `gradle` or `mvn`.
    pub program: &'static str,
    /// The copy of it that comes with the project.
    pub wrapper: Option<PathBuf>,
    pub dir: PathBuf,
    pub args: Vec<String>,
    /// Full name of the class.
    pub class: String,
}

/// Tells whether a class with this name has tests, by the rules of Maven.
pub(crate) fn is_java_test(stem: &str) -> bool {
    ["Test", "Tests", "TestCase", "IT"]
        .iter()
        .any(|end| stem.ends_with(end))
        || stem.starts_with("Test")
}

/// Returns how to run the test `file`, or `None` if no build describes it.
pub(crate) fn java_test(file: &Path, root: &Path) -> Option<JavaTest> {
    const GRADLE: [&str; 2] = ["build.gradle", "build.gradle.kts"];
    let dirs = || {
        let dirs = file.ancestors().skip(1);
        dirs.take_while(|dir| dir.starts_with(root))
    };
    let wrapper = |name: &str| {
        let name = match (name, cfg!(windows)) {
            ("mvnw", true) => "mvnw.cmd".to_string(),
            (_, true) => format!("{name}.bat"),
            (_, false) => name.to_string(),
        };
        let places = dirs().map(|dir| dir.join(&name));
        places.into_iter().find(|place| place.is_file())
    };
    let class = java_class(file, root)?;
    let module = dirs().find(|dir| {
        let has = |name: &&str| dir.join(name).is_file();
        GRADLE.iter().any(has) || has(&"pom.xml")
    })?;
    if !module.join("pom.xml").is_file() || GRADLE.iter().any(|name| module.join(name).is_file()) {
        return Some(JavaTest {
            program: "gradle",
            wrapper: wrapper("gradlew"),
            // Gradle finds the rest of the project itself, and only runs the tests of this part.
            dir: module.to_path_buf(),
            args: vec!["test".to_string()],
            class,
        });
    }
    // The other modules have to be built as well if this one needs them.
    let has_modules = |dir: &&Path| {
        let text = read_text_within(root, &dir.join("pom.xml"));
        text.is_ok_and(|text| text.contains("<module>"))
    };
    let top = dirs().filter(has_modules).last().unwrap_or(module);
    let mut args = vec!["-q".to_string(), "-B".to_string()];
    if let Ok(name) = module.strip_prefix(top) {
        if !name.as_os_str().is_empty() {
            let name = name.to_string_lossy().replace('\\', "/");
            args.extend(["-pl".to_string(), name, "-am".to_string()]);
            // They have no test with this name.
            args.push("-Dsurefire.failIfNoSpecifiedTests=false".to_string());
            args.push("-DfailIfNoTests=false".to_string());
        }
    }
    args.push("test".to_string());
    Some(JavaTest {
        program: "mvn",
        wrapper: wrapper("mvnw"),
        dir: top.to_path_buf(),
        args,
        class,
    })
}

/// Returns the name of the class in `file` with its package.
fn java_class(file: &Path, root: &Path) -> Option<String> {
    let stem = file.file_stem()?.to_str()?;
    let text = read_text_within(root, file).ok()?;
    let package = text.lines().find_map(|line| {
        let name = line.trim().strip_prefix("package ")?;
        Some(name.split(';').next()?.trim().to_string())
    });
    Some(match package {
        Some(package) => format!("{package}.{stem}"),
        None => stem.to_string(),
    })
}

/// Returns the messages of the tests of Gradle that failed since `time`. It only prints where they
/// did.
pub(crate) fn gradle_failures(dir: &Path, time: SystemTime) -> Vec<String> {
    let results = dir.join("build").join("test-results").join("test");
    let entries = fs::read_dir(results).into_iter().flatten().flatten();
    let mut failures = Vec::new();
    for entry in entries.take(MAX_REPORTS) {
        let path = entry.path();
        let written = entry.metadata().and_then(|metadata| metadata.modified());
        let is_report = path.extension().is_some_and(|end| end == "xml");
        if !is_report || !written.is_ok_and(|written| written >= time) {
            continue;
        }
        if let Ok(text) = read_text_within(dir, &path) {
            failures.extend(report_failures(&text));
        }
    }
    failures.sort();
    failures
}

/// Returns the failures in a report in the format of JUnit.
fn report_failures(text: &str) -> Vec<String> {
    let attribute = |tag: &str, name: &str| {
        let start = tag.find(&format!(" {name}=\""))? + name.len() + 3;
        let length = tag[start..].find('"')?;
        Some(unescape_xml(&tag[start..start + length]))
    };
    let mut failures = Vec::new();
    for case in text.split("<testcase ").skip(1) {
        let case = case.split("</testcase>").next().unwrap_or(case);
        let failed = ["<failure ", "<error "]
            .iter()
            .find_map(|tag| case.split_once(tag));
        if let Some((head, failure)) = failed {
            let head = format!(" {head}");
            let test = attribute(&head, "name").unwrap_or_default();
            let class = attribute(&head, "classname").unwrap_or_default();
            let class = class.rsplit('.').next().unwrap_or_default();
            let message = attribute(&format!(" {failure}"), "message").unwrap_or_default();
            let message: String = message.chars().take(MAX_MESSAGE_CHARS).collect();
            failures.push(format!("{class}.{test}: {message}"));
        }
    }
    failures
}

fn unescape_xml(text: &str) -> String {
    let mut text = text.to_string();
    for (escaped, plain) in [
        ("&#10;", " "),
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&quot;", "\""),
        ("&apos;", "'"),
        ("&amp;", "&"),
    ] {
        text = text.replace(escaped, plain);
    }
    text
}

/// An entry of `compile_commands.json`.
#[derive(Deserialize)]
struct CompileCommand {
    directory: PathBuf,
    file: PathBuf,
    #[serde(default)]
    output: Option<String>,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    arguments: Vec<String>,
}

/// What CMake left in the directory of a build.
#[derive(Debug, Default)]
pub(crate) struct CmakeBuild {
    pub dir: PathBuf,
    /// The targets that each file is compiled for.
    targets: HashMap<PathBuf, BTreeSet<String>>,
    /// The names that `ctest` has for the tests in each target.
    tests: HashMap<String, BTreeSet<String>>,
    /// The generator builds several variants side by side, one of which has to be named.
    pub has_variants: bool,
}

/// Builds that were looked at already, by the file with their commands.
#[derive(Default)]
pub(crate) struct CmakeBuilds(HashMap<PathBuf, Option<CmakeBuild>>);

impl CmakeBuilds {
    /// Returns the build that compiles `file`, which has to be in the directory `root`.
    pub fn of(&mut self, file: &Path, root: &Path) -> Option<&CmakeBuild> {
        let commands = compile_commands_of(file)?;
        let commands = confine_path_to_workspace(&commands, root).ok()?;
        let build = self.0.entry(commands);
        let build = build.or_insert_with_key(|commands| CmakeBuild::read(commands, root));
        build.as_ref()
    }

    /// Returns the build in the directory `dir`.
    pub fn in_dir(&self, dir: &Path) -> Option<&CmakeBuild> {
        let mut builds = self.0.values().flatten();
        builds.find(|build| build.dir == dir)
    }
}

impl CmakeBuild {
    fn read(commands: &Path, root: &Path) -> Option<Self> {
        let bytes = read_file(commands, MAX_COMMANDS_BYTES).ok()?;
        let commands: Vec<CompileCommand> = serde_json::from_slice(&bytes).ok()?;
        let first = &commands.first()?.directory;
        let mut dirs = first.ancestors();
        let dir = dirs.find(|dir| dir.join("CMakeCache.txt").is_file())?;
        let dir = confine_path_to_workspace(dir, root).ok()?;
        let cache = read_text_within(root, &dir.join("CMakeCache.txt")).unwrap_or_default();

        let mut targets: HashMap<PathBuf, BTreeSet<String>> = HashMap::new();
        for command in commands {
            if let Some(target) = command.target() {
                let file = command.directory.join(&command.file);
                targets.entry(comparable(&file)).or_default().insert(target);
            }
        }
        Some(Self {
            tests: registered_tests(&dir, root),
            has_variants: cache.contains("\nCMAKE_CONFIGURATION_TYPES"),
            dir,
            targets,
        })
    }

    /// Returns the targets with tests that `file` is compiled for.
    pub fn test_targets(&self, file: &Path) -> Vec<&str> {
        let targets = self.targets.get(&comparable(file)).into_iter().flatten();
        let targets = targets.map(String::as_str);
        targets
            .filter(|target| self.tests.contains_key(*target))
            .collect()
    }

    /// Returns a pattern for the names of all tests in `targets`.
    pub fn pattern(&self, targets: &[String]) -> String {
        let names = targets
            .iter()
            .filter_map(|target| self.tests.get(target))
            .flatten();
        let names: Vec<String> = names.map(|name| escape_pattern(name)).collect();
        match names.as_slice() {
            [name] => format!("^{name}$"),
            names => format!("^({})$", names.join("|")),
        }
    }
}

impl CompileCommand {
    /// Returns the target from the name of the object file, which looks like
    /// `test/CMakeFiles/cart_test.dir/cart.cpp.o`.
    fn target(&self) -> Option<String> {
        let texts = [&self.output, &self.command];
        let mut texts = texts.into_iter().flatten().chain(&self.arguments);
        texts.find_map(|text| {
            let text = text.replace('\\', "/");
            let (_, rest) = text.split_once("CMakeFiles/")?;
            Some(rest.split_once(".dir/")?.0.to_string())
        })
    }
}

/// Makes paths from different sources equal if they name the same file.
fn comparable(path: &Path) -> PathBuf {
    let path = display_path(path).replace('\\', "/");
    let path = if cfg!(windows) {
        path.to_lowercase()
    } else {
        path
    };
    PathBuf::from(path)
}

/// Returns the names of the tests that each target is run for, according to what CMake wrote for
/// `ctest`. The program of a test has the name of its target.
fn registered_tests(dir: &Path, root: &Path) -> HashMap<String, BTreeSet<String>> {
    let mut tests: HashMap<String, BTreeSet<String>> = HashMap::new();
    let mut dirs = vec![dir.to_path_buf()];
    let mut left = MAX_BUILD_ENTRIES;
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            if left == 0 {
                return tests;
            }
            left -= 1;
            let name = entry.file_name().to_string_lossy().into_owned();
            // Links are not followed.
            let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
            if is_dir && name != "CMakeFiles" && name != ".git" {
                dirs.push(entry.path());
            } else if name == "CTestTestfile.cmake" || name.ends_with("_tests.cmake") {
                let text = read_text_within(root, &entry.path()).unwrap_or_default();
                for (test, program) in added_tests(&text) {
                    let program = program.replace('\\', "/");
                    let program = program.rsplit('/').next().unwrap_or_default();
                    let target = program.strip_suffix(".exe").unwrap_or(program);
                    tests.entry(target.to_string()).or_default().insert(test);
                }
            }
        }
    }
    tests
}

/// Returns the name and the program of each `add_test(name "program" ...)` in a script of CMake.
fn added_tests(text: &str) -> Vec<(String, String)> {
    let mut tests = Vec::new();
    for call in text.split("add_test(").skip(1) {
        let Some((name, rest)) = argument(call) else {
            continue;
        };
        if let Some((program, _)) = argument(rest) {
            tests.push((name, program));
        }
    }
    tests
}

/// Reads an argument in one of the notations of CMake: `[=[a b]=]`, `"a b"` or `ab`.
fn argument(text: &str) -> Option<(String, &str)> {
    let text = text.trim_start();
    if let Some(rest) = text.strip_prefix('[') {
        let level = rest.find('[')?;
        let end = format!("]{}]", &rest[..level]);
        if rest[..level].chars().all(|c| c == '=') {
            let (value, rest) = rest[level + 1..].split_once(&end)?;
            return Some((value.to_string(), rest));
        }
    }
    if let Some(rest) = text.strip_prefix('"') {
        let mut value = String::new();
        let mut chars = rest.char_indices();
        while let Some((at, c)) = chars.next() {
            match c {
                '"' => return Some((value, &rest[at + 1..])),
                '\\' => value.push(chars.next()?.1),
                _ => value.push(c),
            }
        }
        return None;
    }
    let end = text.find(|c: char| c.is_whitespace() || c == ')')?;
    (end > 0).then(|| (text[..end].to_string(), &text[end..]))
}

/// Makes a pattern for `ctest` that only matches `text`.
fn escape_pattern(text: &str) -> String {
    let mut pattern = String::new();
    for c in text.chars() {
        if "\\^$.|?*+()[]{}".contains(c) {
            pattern.push('\\');
        }
        pattern.push(c);
    }
    pattern
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tests_are_read_from_scripts_of_cmake() {
        let text = r#"
# add_test in a comment
add_test([=[cart total]=] "C:/shop/build/cart_test.exe" "--fast")
set_tests_properties([=[cart total]=] PROPERTIES  _BACKTRACE_TRIPLES "")
add_test(price "/shop/build/price \"x\"/price_test")
add_test([==[Cart.Adds]==] /shop/build/cart_test [==[--gtest_filter=Cart.Adds]==])
add_test(broken"#;
        let tests = added_tests(text);
        let tests: Vec<_> = tests
            .iter()
            .map(|(name, program)| (&**name, &**program))
            .collect();
        assert_eq!(
            tests,
            [
                ("cart total", "C:/shop/build/cart_test.exe"),
                ("price", "/shop/build/price \"x\"/price_test"),
                ("Cart.Adds", "/shop/build/cart_test"),
            ]
        );
        assert_eq!(escape_pattern("Cart.Adds/0"), "Cart\\.Adds/0");
    }

    #[test]
    fn failures_come_with_their_message() {
        let report = "<testsuite name=\"shop.CartTest\">
  <testcase name=\"adds()\" classname=\"shop.CartTest\" time=\"0.1\"/>
  <testcase name=\"total()\" classname=\"shop.CartTest\" time=\"0.1\">
    <failure message=\"expected: &lt;3&gt; but was: &lt;4&gt;\" type=\"x\">at shop</failure>
  </testcase>
</testsuite>";
        assert_eq!(
            report_failures(report),
            ["CartTest.total(): expected: <3> but was: <4>"]
        );
    }
}
