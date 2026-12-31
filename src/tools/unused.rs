//! Lists what a project defines but never uses.
//!
//! Where a name is defined only once, the text of all files shows whether anything uses it. Where
//! several things have the same name, the language servers tell which of them is meant. This is made
//! to be read, and never deletes anything: a framework may call a function that nothing in the
//! project mentions.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;
use tokio::task::spawn_blocking;
use tokio::time::Instant;

use crate::daemon::files::{read_source_text, read_text_within};
use crate::daemon::root::Language;
use crate::error::Result;
use crate::lsp::fuzzy::defined_names;
use crate::lsp::masking::{mask_comments, mask_non_code};
use crate::tools::callers::{is_import, symbols_around, uses_of, Use};
use crate::tools::check::describe_files;
use crate::tools::delete::Definition;
use crate::tools::dependents::project_dir;
use crate::tools::leftovers::{find_leftovers, Leftovers, UnusedFile, UnusedLibrary};
use crate::tools::outline::{symbols_of_all, OutlineSymbol};
use crate::tools::path_filter::is_production_path;
use crate::tools::rename::{contains_word, is_word_char};
use crate::tools::sources::{read_other_files, read_source_files};
use crate::tools::{
    ask_for_all, confine_to_current_workspace, finish_report, format_path_display, SourceLines,
    ToolBackend,
};

/// Time after which nothing more is looked up, see [`crate::tools::find`].
const TIME_LIMIT: Duration = Duration::from_secs(45);

/// Names that are defined more often are not looked at. Nearly always, they are parts of an
/// interface.
const MAX_DEFINITIONS: usize = 6;

/// Names of several things are not looked at if they occur more often than that for each.
const MAX_PLACES_EACH: usize = 3;

/// Definitions that are looked up with a language server because their name is ambiguous.
const MAX_LOOKUPS: usize = 300;

/// Places noted for a name. If there are more, something uses it.
const MAX_PLACES: usize = 60;

/// Entries in a report. Nobody would read more at once.
const MAX_LISTED: usize = 60;

/// Something that nothing uses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Unused {
    pub name: String,
    pub kind: String,
    pub path: String,
    /// 1-based.
    pub start_line: u32,
    /// 1-based and included.
    pub end_line: u32,
    /// Only tests, benchmarks or examples use it.
    pub only_tests: bool,
    /// Why it may be needed nevertheless.
    pub notes: Vec<&'static str>,
}

/// Result of `unused`.
#[derive(Debug, Default, Serialize)]
pub struct UnusedSummary {
    pub path: String,
    /// Those that are most certainly not needed come first.
    pub unused: Vec<Unused>,
    /// Files that nothing imports, if this is about a directory.
    pub unused_files: Vec<UnusedFile>,
    /// Libraries that nothing names, if this is about a directory with the file that requires them.
    pub unused_libraries: Vec<UnusedLibrary>,
    /// Number of files that were searched for definitions.
    pub files: usize,
    /// Names that too many things have to look at each.
    pub frequent: usize,
    /// Names that are strings or occur in other files, where a framework may find them.
    pub named_elsewhere: usize,
    /// Why there may be more.
    pub notes: Vec<String>,
    /// A server had not loaded its project yet.
    pub indexing: bool,
}

impl UnusedSummary {
    /// Returns false if something could not be looked at.
    pub fn is_complete(&self) -> bool {
        self.notes.is_empty() && !self.indexing
    }
}

/// Code outside of the project may use it.
const PUBLIC: &str = "public";
/// Code that is not in the class, but only knows its base.
const INHERITED: &str = "may be called through a base class or interface";
const IMPORTED: &str = "imported, but not used";

/// Something that seems to be defined in the text of a file.
struct Candidate {
    file: PathBuf,
    name: String,
    /// 1-based.
    line: u32,
}

/// A place with a name in a file, which goes by its index, and in a line, which is 1-based.
type Place = (usize, u32);

/// What the code of a project says about one name.
#[derive(Default)]
struct Occurrences {
    /// All of them, with the definitions.
    places: Vec<Place>,
    definitions: Vec<Place>,
}

impl Occurrences {
    /// Tells whether several things have the name, and it is used so often that it is not worth the
    /// time to find out whether that is true for each.
    fn is_common(&self) -> bool {
        let definitions = self.definitions.len();
        definitions > MAX_DEFINITIONS
            || (definitions > 1 && self.places.len() > definitions * MAX_PLACES_EACH)
    }
}

/// What the text of a project says about its names.
#[derive(Default)]
struct Names {
    candidates: Vec<Candidate>,
    /// The files of the project.
    files: Vec<PathBuf>,
    occurrences: HashMap<String, Occurrences>,
    /// Number of files that were searched for definitions.
    searched: usize,
    frequent: usize,
    named_elsewhere: usize,
    truncated: bool,
}

impl Names {
    /// Returns the places with `name`.
    fn uses(&self, places: &[Place]) -> Vec<Use> {
        let places = places.iter();
        places
            .map(|(file, line)| Use {
                file: self.files[*file].clone(),
                line: *line,
            })
            .collect()
    }
}

/// A candidate that is a definition indeed.
struct Definite {
    file: PathBuf,
    name: String,
    kind: String,
    line: u32,
    lines: (u32, u32),
    notes: Vec<&'static str>,
}

/// Finds what is defined in the file or directory `path` and used nowhere in its project.
pub async fn execute_unused(backend: &ToolBackend, path: &Path) -> Result<UnusedSummary> {
    let (scope, root) = confine_to_current_workspace(path)?;
    let deadline = Instant::now() + TIME_LIMIT;
    let project = project_dir(&scope.join("any"), &root);
    let names = {
        let (scope, project, root) = (scope.clone(), project.clone(), root.clone());
        spawn_blocking(move || names(&scope, &project, &root))
    };
    let leftovers = {
        let (scope, project, root) = (scope.clone(), project.clone(), root.clone());
        spawn_blocking(move || match scope.is_dir() {
            true => find_leftovers(&scope, &project, &root),
            false => Leftovers::default(),
        })
    };
    let mut names = names.await.map_err(std::io::Error::from)??;
    let leftovers = leftovers.await.map_err(std::io::Error::from)?;
    let cwd = std::env::current_dir().ok();
    let mut summary = UnusedSummary {
        path: format_path_display(&scope, cwd.as_deref()),
        files: names.searched,
        frequent: names.frequent,
        named_elsewhere: names.named_elsewhere,
        unused_files: leftovers.files,
        unused_libraries: leftovers.libraries,
        ..UnusedSummary::default()
    };
    if names.truncated {
        summary
            .notes
            .push("the project has too many files to look at all of them".to_string());
    }

    let mut search = Search {
        backend,
        root: &root,
        deadline,
        texts: HashMap::new(),
        outlines: HashMap::new(),
        source: SourceLines::new(&root),
        summary,
    };
    let candidates = std::mem::take(&mut names.candidates);
    let definitions = search.definitions(candidates).await;
    let found = search.without_users(definitions, &names).await;
    let mut summary = search.summary;
    summary.unused = found
        .into_iter()
        .map(|(definition, only_tests)| Unused {
            path: format_path_display(&definition.file, cwd.as_deref()),
            name: definition.name,
            kind: definition.kind,
            start_line: definition.lines.0,
            end_line: definition.lines.1,
            only_tests,
            notes: definition.notes,
        })
        .collect();
    summary.unused.sort_by(|a, b| {
        let key = |unused: &Unused| (unused.only_tests, unused.notes.len());
        (key(a), &a.path, a.start_line).cmp(&(key(b), &b.path, b.start_line))
    });
    Ok(summary)
}

/// Finds what is defined in `scope`, and where the `project` has these names.
fn names(scope: &Path, project: &Path, root: &Path) -> Result<Names> {
    let define = |path: &Path, text: &str| {
        let Ok(language) = Language::from_path(path) else {
            return Vec::new();
        };
        if !is_production_path(&format_path_display(path, Some(root))) {
            return Vec::new();
        }
        let mut names = defined_names(text, language);
        names.retain(|(name, _)| !is_entry_point(name));
        names
    };
    let (searched, defined, mut truncated) = if scope.is_file() {
        let text = read_source_text(scope)?;
        let defined = define(scope, &text);
        (vec![scope.to_path_buf()], vec![defined], false)
    } else {
        let (found, defined) = read_source_files(scope, root, |path, text| define(path, &text));
        (found.files, defined, found.truncated)
    };
    let known: HashSet<&str> = defined
        .iter()
        .flatten()
        .map(|(name, _)| name.as_str())
        .collect();

    let look = |path: &Path, text: String| {
        let Ok(language) = Language::from_path(path) else {
            return FileNames::default();
        };
        FileNames::of(&text, language, &known)
    };
    let (sources, found) = read_source_files(project, root, look);
    truncated |= sources.truncated;
    let mut names = Names {
        files: sources.files,
        searched: searched.len(),
        truncated,
        ..Names::default()
    };
    let mut named: BTreeSet<String> = BTreeSet::new();
    for (file, found) in found.into_iter().enumerate() {
        for (name, line) in found.places {
            let of_name = names.occurrences.entry(name).or_default();
            if of_name.places.len() < MAX_PLACES {
                of_name.places.push((file, line));
            }
        }
        for (name, line) in found.definitions {
            let of_name = names.occurrences.entry(name).or_default();
            of_name.definitions.push((file, line));
        }
        named.extend(found.strings);
    }
    let (_, others) = read_other_files(project, root, |path, text| {
        // Documentation does not use anything.
        let extension = path.extension().and_then(|extension| extension.to_str());
        if matches!(extension, Some("md" | "mdx" | "rst" | "txt")) {
            return BTreeSet::new();
        }
        let found = words(&text).filter(|word| known.contains(word));
        found.map(str::to_string).collect()
    });
    let configured: BTreeSet<String> = others.into_iter().flatten().collect();

    let mut left_out: [BTreeSet<&str>; 2] = Default::default();
    for (file, defined) in searched.iter().zip(&defined) {
        // Nothing looks up a function of Rust by its name.
        let is_rust = Language::from_path(file).is_ok_and(|language| language == Language::Rust);
        for (name, line) in defined {
            let of_name = names.occurrences.get(name);
            if of_name.is_some_and(Occurrences::is_common) {
                left_out[0].insert(name);
            } else if !is_rust && (named.contains(name) || configured.contains(name)) {
                left_out[1].insert(name);
            } else {
                names.candidates.push(Candidate {
                    file: file.clone(),
                    name: name.clone(),
                    line: line + 1,
                });
            }
        }
    }
    names.frequent = left_out[0].len();
    names.named_elsewhere = left_out[1].len();
    Ok(names)
}

/// Where one file has some names. The lines are 1-based.
#[derive(Default)]
struct FileNames {
    places: Vec<(String, u32)>,
    definitions: Vec<(String, u32)>,
    /// Those that a string consists of.
    strings: BTreeSet<String>,
}

impl FileNames {
    fn of(text: &str, language: Language, known: &HashSet<&str>) -> Self {
        let mut found = Self::default();
        let code = mask_non_code(text, language);
        for (line, number) in code.lines().zip(1..) {
            for word in words(line).filter(|word| known.contains(word)) {
                found.places.push((word.to_string(), number));
            }
        }
        let definitions = defined_names(text, language).into_iter();
        found.definitions = definitions
            .filter(|(name, _)| known.contains(name.as_str()))
            .map(|(name, line)| (name, line + 1))
            .collect();
        let with_strings = mask_comments(text, language);
        for ((line, code), number) in with_strings.lines().zip(code.lines()).zip(1..) {
            let mut at = 0;
            for word in line.split(|c| !is_word_char(c)) {
                let end = at + word.len();
                let is_code = code.get(at..end) == Some(word);
                // `'total'`, `"shop.total"` and `"total(1)"`, but not a word in a sentence.
                let starts = line[..at].ends_with(['"', '\'', '`', '.', '#', ':', '/', '@']);
                let ends = line[end..].starts_with(['"', '\'', '`', '.', '(', ':', ',']);
                // `"{total}"` is code in Rust.
                let is_argument = match language {
                    Language::Rust => {
                        line[..at].ends_with('{') && line[end..].starts_with(['}', ':'])
                    }
                    // So is `"$total"` in Kotlin.
                    Language::Kotlin => line[..at].ends_with('$'),
                    _ => false,
                };
                if !is_code && known.contains(word) {
                    if is_argument {
                        found.places.push((word.to_string(), number));
                    } else if starts && ends {
                        found.strings.insert(word.to_string());
                    }
                }
                at = end + line[end..].chars().next().map_or(0, char::len_utf8);
            }
        }
        found
    }
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c| !is_word_char(c))
        .filter(|word| !word.is_empty())
}

/// Tells whether something else than code calls what has this name.
pub(crate) fn is_entry_point(name: &str) -> bool {
    matches!(name, "main" | "init" | "constructor")
        || (name.starts_with("__") && name.ends_with("__"))
}

/// Tells whether an attribute, decorator or annotation in the lines of code above and before a name
/// may lead to calls that no server knows of.
fn is_registered(head: &str, language: Language) -> bool {
    const HARMLESS: [&str; 24] = [
        "allow",
        "cached_property",
        "cfg",
        "classmethod",
        "cold",
        "dataclass",
        "dataclasses",
        "derive",
        "Deprecated",
        "deprecated",
        "doc",
        "expect",
        "functools",
        "inline",
        "lru_cache",
        "must_use",
        "NonNull",
        "NotNull",
        "Nullable",
        "property",
        "repr",
        "serde",
        "staticmethod",
        "SuppressWarnings",
    ];
    let mark = match language {
        Language::Rust => "#[",
        Language::CSharp => "[",
        _ => "@",
    };
    let marks = head.match_indices(mark).map(|(at, _)| {
        let name = &head[at + mark.len()..];
        let end = name.find(|c| !is_word_char(c)).unwrap_or(name.len());
        &name[..end]
    });
    let mut marks = marks.filter(|name| !name.is_empty() && *name != "interface");
    let is_exported = matches!(language, Language::C | Language::Cpp)
        && ["extern", "__declspec", "__attribute__", "dllexport"]
            .iter()
            .any(|word| contains_word(head, word));
    is_exported || marks.any(|name| !HARMLESS.contains(&name))
}

/// Finds out what is behind the candidates.
struct Search<'a> {
    backend: &'a ToolBackend,
    root: &'a Path,
    deadline: Instant,
    /// The code of files, without comments and strings.
    texts: HashMap<PathBuf, (String, Vec<String>)>,
    outlines: HashMap<PathBuf, Vec<OutlineSymbol>>,
    source: SourceLines,
    summary: UnusedSummary,
}

impl Search<'_> {
    /// Returns the candidates that are functions, types and the like according to their server.
    async fn definitions(&mut self, candidates: Vec<Candidate>) -> Vec<Definite> {
        let mut by_file: BTreeMap<PathBuf, Vec<Candidate>> = BTreeMap::new();
        for candidate in candidates {
            by_file
                .entry(candidate.file.clone())
                .or_default()
                .push(candidate);
        }
        self.load(by_file.keys().cloned().collect()).await;
        let mut public = Public::new(self.root);
        let mut found = Vec::new();
        for (file, candidates) in by_file {
            let (Some(symbols), Some((text, code))) =
                (self.outlines.get(&file), self.texts.get(&file))
            else {
                continue;
            };
            let Ok(language) = Language::from_path(&file) else {
                continue;
            };
            for candidate in candidates {
                let definition = Definition::find(symbols, &candidate.name, candidate.line);
                let Some(definition) = definition else {
                    continue;
                };
                let symbol = definition.symbol;
                let is_wanted = symbol.is_function() || symbol.is_container() || {
                    matches!(
                        symbol.kind.as_str(),
                        "const" | "var" | "sym" | "prop" | "type_param"
                    ) && definition.around.is_empty()
                };
                // What is in a function is only of interest there, and members of objects are
                // often used by other names.
                let is_reachable = definition.around.iter().all(|around| around.is_container());
                let is_special = matches!(symbol.kind.as_str(), "ctor" | "op" | "mod" | "file");
                // The values of a C enumeration are used without its name.
                let is_unscoped = symbol.kind == "enum"
                    && matches!(language, Language::C | Language::Cpp)
                    && !code
                        .get(candidate.line as usize - 1)
                        .is_some_and(|line| contains_word(line, "class"));
                if !is_wanted || !is_reachable || is_special || is_unscoped {
                    continue;
                }
                let lines = definition.lines(text, language);
                let head = code[lines.0 as usize - 1..(candidate.line as usize).min(code.len())]
                    .join("\n");
                if is_registered(&head, language) || definition.is_replacement(code, language) {
                    continue;
                }
                let is_in_test = definition
                    .around
                    .iter()
                    .any(|around| is_test_module(around));
                if is_in_test {
                    continue;
                }
                let mut notes = Vec::new();
                if public.has(&file, language, &candidate.name, &head) {
                    notes.push(PUBLIC);
                }
                if definition.may_be_inherited(code, language) {
                    notes.push(INHERITED);
                }
                found.push(Definite {
                    file: file.clone(),
                    kind: symbol.kind.clone(),
                    name: candidate.name,
                    line: candidate.line,
                    lines,
                    notes,
                });
            }
        }
        found
    }

    /// Reads the outlines and the code of `files`, as far as there is time.
    async fn load(&mut self, files: Vec<PathBuf>) {
        let mut files = files;
        files.retain(|file| !self.outlines.contains_key(file));
        let answers = symbols_of_all(self.backend, &files, self.root, self.deadline).await;
        let mut missing = 0;
        for (file, answer) in files.into_iter().zip(answers) {
            match answer {
                Some(Ok((symbols, indexing))) => {
                    self.summary.indexing |= indexing;
                    let Ok(language) = Language::from_path(&file) else {
                        continue;
                    };
                    let text = read_source_text(&file).unwrap_or_default();
                    let code = mask_non_code(&text, language);
                    let code = code.lines().map(str::to_string).collect();
                    self.texts.insert(file.clone(), (text, code));
                    self.outlines.insert(file, symbols);
                }
                Some(Err(err)) => {
                    let note = err.user_message();
                    if !self.summary.notes.contains(&note) {
                        self.summary.notes.push(note);
                    }
                }
                None => missing += 1,
            }
        }
        if missing > 0 {
            let files = describe_files(missing);
            self.summary
                .notes
                .push(format!("not enough time for {files}, name a directory"));
        }
    }

    /// Asks the servers who uses what several definitions share a name with. Returns the uses of each
    /// place with a definition, as far as they are known.
    async fn look_up(
        &mut self,
        definitions: &[Definite],
        names: &Names,
    ) -> HashMap<Place, Option<Vec<Use>>> {
        let ambiguous: BTreeSet<&str> = definitions
            .iter()
            .map(|definition| definition.name.as_str())
            .filter(|name| names.occurrences[*name].definitions.len() > 1)
            .collect();
        let mut places: Vec<(&str, Place)> = Vec::new();
        // Those with the fewest uses are the most likely to have none.
        let mut ambiguous: Vec<&str> = ambiguous.into_iter().collect();
        ambiguous.sort_by_key(|name| names.occurrences[*name].places.len());
        for name in ambiguous {
            let definitions = names.occurrences[name].definitions.iter();
            places.extend(definitions.map(|place| (name, *place)));
        }
        if places.len() > MAX_LOOKUPS {
            places.truncate(MAX_LOOKUPS);
            let note = "too many things have the same names, name a directory";
            self.summary.notes.push(note.to_string());
        }
        let answers = {
            let (backend, root) = (self.backend, self.root);
            let ask = |index: usize| {
                let (name, (file, line)) = places[index];
                uses_of(backend, &names.files[file], name, Some(line), root)
            };
            ask_for_all(places.len(), self.deadline, ask).await
        };
        if answers.iter().any(Option::is_none) {
            let note = "not enough time to look up everything, name a directory";
            self.summary.notes.push(note.to_string());
        }
        let mut found = HashMap::new();
        for ((name, place), answer) in places.into_iter().zip(answers) {
            let uses = answer.and_then(Result::ok).filter(|uses| {
                self.summary.indexing |= uses.indexing;
                // Otherwise, it was something else that only looks like a definition.
                uses.name == name && uses.line == place.1 && !uses.uses.is_empty()
            });
            found.insert(place, uses.map(|uses| uses.uses));
        }
        found
    }

    /// Returns the definitions without a use, and whether tests use them.
    async fn without_users(
        &mut self,
        definitions: Vec<Definite>,
        names: &Names,
    ) -> Vec<(Definite, bool)> {
        let known = self.look_up(&definitions, names).await;
        let file_ids: HashMap<&PathBuf, usize> = names.files.iter().zip(0..).collect();
        let mut open: Vec<(Definite, Vec<Use>, bool)> = Vec::new();
        for mut definition in definitions {
            let Some(occurrences) = names.occurrences.get(&definition.name) else {
                continue;
            };
            let mut uses = names.uses(&occurrences.places);
            if occurrences.definitions.len() > 1 {
                // Each place that belongs to one of the others is no use of this one. All that no
                // server knows, for example in code for another system, may be one.
                let own = file_ids
                    .get(&definition.file)
                    .map(|file| (*file, definition.line));
                let Some(Some(_)) = own.and_then(|own| known.get(&own)) else {
                    continue;
                };
                let others = occurrences.definitions.iter();
                let others = others.filter(|place| Some(**place) != own);
                let of_others: HashSet<(&Path, u32)> = others
                    .filter_map(|place| known.get(place)?.as_ref())
                    .flatten()
                    .map(|place| (place.file.as_path(), place.line))
                    .collect();
                let own_uses = own.and_then(|own| known.get(&own)?.as_ref());
                let own_uses: HashSet<(&Path, u32)> = own_uses
                    .into_iter()
                    .flatten()
                    .map(|place| (place.file.as_path(), place.line))
                    .collect();
                uses.retain(|place| {
                    let place = (place.file.as_path(), place.line);
                    own_uses.contains(&place) || !of_others.contains(&place)
                });
            }
            let (first, last) = definition.lines;
            let mut others = Vec::new();
            let mut only_tests = false;
            let mut is_imported = false;
            for found in uses {
                let is_own = found.file == definition.file && (first..=last).contains(&found.line);
                if is_own || self.is_declaration(&found, &definition.name) {
                    continue;
                }
                if is_import(self.source.lines(&found.file), found.line as usize - 1) {
                    is_imported = true;
                } else if self.is_test(&found) {
                    only_tests = true;
                } else {
                    others.push(found);
                }
            }
            if is_imported && !only_tests {
                definition.notes.push(IMPORTED);
            }
            open.push((definition, others, only_tests));
        }

        // What only unused code uses is not needed either.
        let mut found: Vec<(Definite, bool)> = Vec::new();
        loop {
            // Whether the unused code around a place is used by tests.
            let user = |place: &Use| {
                let around = found.iter().find(|(unused, _)| {
                    let (first, last) = unused.lines;
                    unused.file == place.file && (first..=last).contains(&place.line)
                });
                around.map(|(_, only_tests)| *only_tests)
            };
            let (unused, rest): (Vec<_>, Vec<_>) = open
                .into_iter()
                .partition(|(_, uses, _)| uses.iter().all(|place| user(place).is_some()));
            open = rest;
            if unused.is_empty() {
                return found;
            }
            let unused: Vec<(Definite, bool)> = unused
                .into_iter()
                .map(|(definition, uses, tests)| {
                    let by_tests = uses.iter().any(|place| user(place) == Some(true));
                    (definition, tests || by_tests)
                })
                .collect();
            found.extend(unused);
        }
    }

    /// Tells whether a place declares `name` once more, like a header in C.
    fn is_declaration(&mut self, place: &Use, name: &str) -> bool {
        let language = Language::from_path(&place.file);
        let Ok(language @ (Language::C | Language::Cpp)) = language else {
            return false;
        };
        let line = self.source.lines(&place.file).get(place.line as usize - 1);
        let line = line.map(String::as_str).unwrap_or_default();
        let code = line.split("//").next().unwrap_or_default();
        code.trim_end().ends_with([';', '{', '}', ')'])
            && !code.contains('=')
            && !code.trim_start().starts_with("return")
            && code.find(name).is_some_and(|at| !code[..at].contains('('))
            && defined_names(code, language)
                .iter()
                .any(|(found, _)| found == name)
    }

    fn is_test(&self, place: &Use) -> bool {
        if !is_production_path(&format_path_display(&place.file, Some(self.root))) {
            return true;
        }
        let symbols = self.outlines.get(&place.file);
        symbols.is_some_and(|symbols| {
            let around = symbols_around(symbols, place.line);
            around.into_iter().any(is_test_module)
        })
    }
}

fn is_test_module(symbol: &OutlineSymbol) -> bool {
    matches!(symbol.kind.as_str(), "mod" | "namespace")
        && matches!(symbol.name.as_str(), "test" | "tests")
}

impl Definition<'_> {
    /// Tells whether its class has a base, so that code which only knows the base may call it.
    fn may_be_inherited(&self, code: &[String], language: Language) -> bool {
        let Some(class) = self.around.last().filter(|_| self.symbol.is_function()) else {
            // Methods of Go are not in anything. Any interface may ask for them.
            return language == Language::Go
                && self.symbol.kind == "method"
                && self.symbol.bare_name().starts_with(char::is_uppercase);
        };
        let first = class.name_line as usize - 1;
        let last = (class.name_line as usize + 5).min(class.end_line as usize);
        let head = code.get(first..last.min(code.len())).unwrap_or_default();
        let head = head.join("\n");
        let head = match language {
            Language::Python => head.split("):").next().unwrap_or_default(),
            _ => head.split('{').next().unwrap_or_default(),
        };
        match language {
            Language::Python => {
                let bases = head.split_once('(').map_or("", |(_, bases)| bases);
                head.lines().next().is_some_and(|line| line.contains('('))
                    && !matches!(bases.trim(), "" | "object")
            }
            Language::Rust | Language::Go => false,
            Language::C | Language::Cpp => head.replace("::", "").contains(':'),
            _ => contains_word(head, "extends") || contains_word(head, "implements"),
        }
    }
}

/// Finds out what other projects can use.
struct Public<'a> {
    root: &'a Path,
    /// By the directory of a file, whether its package is made for others.
    packages: HashMap<PathBuf, bool>,
}

impl<'a> Public<'a> {
    fn new(root: &'a Path) -> Self {
        Self {
            root,
            packages: HashMap::new(),
        }
    }

    /// `head` is the code from the first line of the definition up to its name.
    fn has(&mut self, file: &Path, language: Language, name: &str, head: &str) -> bool {
        let starts_with = |word: &str| {
            head.lines()
                .last()
                .is_some_and(|line| line.trim_start().starts_with(word))
        };
        let is_marked = match language {
            Language::TypeScript | Language::JavaScript => starts_with("export "),
            Language::Rust => starts_with("pub "),
            Language::Go => name.starts_with(char::is_uppercase),
            Language::Java | Language::CSharp => {
                starts_with("public ") || starts_with("protected ")
            }
            // Everything is public that does not say otherwise.
            Language::Kotlin => !starts_with("private ") && !starts_with("internal "),
            Language::Python | Language::C | Language::Cpp => false,
        };
        is_marked && self.is_for_others(file, language)
    }

    fn is_for_others(&mut self, file: &Path, language: Language) -> bool {
        let dir = file.parent().unwrap_or(file).to_path_buf();
        if let Some(known) = self.packages.get(&dir) {
            return *known;
        }
        let root = self.root;
        let mut dirs = dir.ancestors().take_while(|dir| dir.starts_with(root));
        let answer = match language {
            Language::Rust => dirs
                .find(|dir| dir.join("Cargo.toml").is_file())
                .is_some_and(|package| package.join("src/lib.rs").is_file()),
            Language::TypeScript | Language::JavaScript => {
                let manifest = dirs.find_map(|dir| {
                    let text = read_text_within(root, &dir.join("package.json")).ok()?;
                    serde_json::from_str::<Value>(&text).ok()
                });
                // Without any of these, there is nothing that others could import.
                manifest.is_some_and(|manifest| {
                    let entries = ["main", "module", "exports", "types"];
                    manifest["private"] != true
                        && entries.iter().any(|key| !manifest[key].is_null())
                })
            }
            Language::Go => {
                let text = read_text_within(root, file).unwrap_or_default();
                let is_internal = dir.components().any(|part| part.as_os_str() == "internal");
                !is_internal && !text.lines().any(|line| line.trim_end() == "package main")
            }
            _ => true,
        };
        self.packages.insert(dir, answer);
        answer
    }
}

/// Formats the report, one definition per line.
pub fn format_unused_text(summary: &UnusedSummary) -> String {
    let mut lines = Vec::new();
    let (tests, nobody): (Vec<_>, Vec<_>) =
        summary.unused.iter().partition(|unused| unused.only_tests);
    let (files, libraries) = (&summary.unused_files, &summary.unused_libraries);
    if summary.unused.is_empty() && files.is_empty() && libraries.is_empty() {
        lines.push(format!("{}: found nothing that is unused.", summary.path));
    }
    if !files.is_empty() {
        lines.push("Nothing imports these files:".to_string());
        let file = |file: &UnusedFile| {
            let noun = if file.lines == 1 { "line" } else { "lines" };
            format!("  {} ({} {noun})", file.path, file.lines)
        };
        lines.extend(files.iter().take(MAX_LISTED).map(file));
    }
    if !libraries.is_empty() {
        lines.push("Nothing names these libraries:".to_string());
        let library = |library: &UnusedLibrary| {
            format!("  {}:{}  {}", library.manifest, library.line, library.name)
        };
        lines.extend(libraries.iter().take(MAX_LISTED).map(library));
    }
    for count in [files.len(), libraries.len()] {
        if count > MAX_LISTED {
            lines.push(format!("...and {} more", count - MAX_LISTED));
        }
    }
    let mut left = MAX_LISTED;
    for (title, found) in [
        ("Nothing uses", nobody),
        ("Only tests, benchmarks or examples use", tests),
    ] {
        if found.is_empty() {
            continue;
        }
        let noun = if found.len() == 1 { "this" } else { "these" };
        lines.push(format!("{title} {noun}:"));
        for unused in found.iter().take(left) {
            let lines_of = if unused.start_line == unused.end_line {
                unused.start_line.to_string()
            } else {
                format!("{}-{}", unused.start_line, unused.end_line)
            };
            let notes = if unused.notes.is_empty() {
                String::new()
            } else {
                format!("  ({})", unused.notes.join("; "))
            };
            lines.push(format!(
                "  {}:{lines_of}  {} {}{notes}",
                unused.path, unused.kind, unused.name
            ));
        }
        if found.len() > left {
            lines.push(format!("  ...and {} more", found.len() - left));
        }
        left = left.saturating_sub(found.len());
    }
    if summary
        .unused
        .iter()
        .any(|unused| unused.notes.contains(&PUBLIC))
    {
        lines.push("public: other projects may still use it.".to_string());
    }
    let mut left_out = Vec::new();
    if summary.frequent > 0 {
        left_out.push(format!(
            "{} that several things have and that are used often",
            summary.frequent
        ));
    }
    if summary.named_elsewhere > 0 {
        left_out.push(format!(
            "{} that are also in strings or configuration",
            summary.named_elsewhere
        ));
    }
    if !left_out.is_empty() {
        lines.push(format!("Names not looked at: {}.", left_out.join(", ")));
    }
    let files = describe_files(summary.files);
    lines.push(if summary.is_complete() {
        format!("[status: complete | {files}]")
    } else {
        let notes = if summary.notes.is_empty() {
            "a server was still loading".to_string()
        } else {
            summary.notes.join("; ")
        };
        format!("[status: partial | {files} | {notes}]")
    });
    finish_report(lines, summary.indexing)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn names_in_strings_and_configuration_are_left_out() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let often = "class A { often() {} }\n".repeat(MAX_DEFINITIONS + 1);
        for (name, text) in [
            (
                "a.js",
                "function once() {} // once\nfunction byName() {}\nfunction inHtml() {}\n\
                 function main() {}\nfunction documented() {}\n",
            ),
            ("b.js", "run('byName');\nrun('once upon', once());\n"),
            ("c.js", often.as_str()),
            ("index.html", "<a onclick=\"inHtml()\">"),
            ("README.md", "documented"),
            ("a.test.js", "function helper() {}\n"),
        ] {
            fs::write(root.join(name), text).unwrap();
        }
        let found = names(&root.join("a.js"), &root, &root).unwrap();
        let candidates = found.candidates.iter();
        let candidates: Vec<_> = candidates.map(|c| (c.name.as_str(), c.line)).collect();
        assert_eq!(candidates, [("once", 1), ("documented", 5)]);
        let once = &found.occurrences["once"];
        assert_eq!((once.places.len(), once.definitions.len()), (2, 1));
        let counts = (found.frequent, found.named_elsewhere, found.searched);
        assert_eq!(counts, (0, 2, 1));
        // The class and the method.
        assert_eq!(names(&root.join("c.js"), &root, &root).unwrap().frequent, 2);
        let all = names(&root, &root, &root).unwrap();
        assert!(all.candidates.iter().all(|found| found.name != "helper"));
    }

    #[test]
    fn strings_can_contain_code() {
        let known = HashSet::from(["total", "tax", "a"]);
        let text = "f(\"{total} {tax:?} tax\", \"a b\", a);";
        let found = FileNames::of(text, Language::Rust, &known);
        let places: Vec<&str> = found.places.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(places, ["a", "total", "tax"]);
        assert!(found.strings.is_empty());
        let text = "f('tax'); f('shop.total'); f('a b');";
        let found = FileNames::of(text, Language::JavaScript, &known);
        assert_eq!(
            found.strings.into_iter().collect::<Vec<_>>(),
            ["tax", "total"]
        );
    }

    #[test]
    fn registered_functions_are_told_apart() {
        let is = |head: &str, language| is_registered(head, language);
        assert!(is("@app.route('/')\ndef index", Language::Python));
        assert!(!is("@staticmethod\ndef index", Language::Python));
        assert!(!is("@functools.lru_cache\ndef index", Language::Python));
        assert!(is("@EventHandler\npublic void onTick", Language::Java));
        assert!(!is("@Nullable\npublic void onTick", Language::Java));
        assert!(!is("public @interface Marker", Language::Java));
        assert!(is("#[no_mangle]\npub fn run", Language::Rust));
        assert!(!is(
            "#[derive(Debug)]\n#[serde(default)]\nstruct A",
            Language::Rust
        ));
        assert!(is("extern \"C\" int run", Language::C));
        assert!(!is("int run", Language::C));
    }

    #[test]
    fn packages_tell_what_is_public() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        for (name, text) in [
            (
                "app/package.json",
                "{\"private\": true, \"main\": \"a.js\"}",
            ),
            ("lib/package.json", "{\"main\": \"a.js\"}"),
            ("bin/Cargo.toml", ""),
            ("bin/src/main.rs", ""),
            ("crate/Cargo.toml", ""),
            ("crate/src/lib.rs", ""),
            ("go/a.go", "package main\r\n"),
            ("go/b/b.go", "package b\n"),
            ("go/internal/c/c.go", "package c\n"),
        ] {
            let path = root.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        let has = |file: &str, language, head: &str| {
            Public::new(&root).has(&root.join(file), language, "Total", head)
        };
        let export = "export function Total";
        assert!(has("lib/a.ts", Language::TypeScript, export));
        assert!(!has("lib/a.ts", Language::TypeScript, "function Total"));
        assert!(!has("app/a.ts", Language::TypeScript, export));
        assert!(has(
            "crate/src/a.rs",
            Language::Rust,
            "/// Text.\npub fn Total"
        ));
        assert!(!has(
            "crate/src/a.rs",
            Language::Rust,
            "pub(crate) fn Total"
        ));
        assert!(!has("bin/src/a.rs", Language::Rust, "pub fn Total"));
        assert!(has("go/b/b.go", Language::Go, "func Total"));
        assert!(!has("go/a.go", Language::Go, "func Total"));
        assert!(!has("go/internal/c/c.go", Language::Go, "func Total"));
    }

    #[test]
    fn base_classes_may_lead_to_calls() {
        let child = |name: &str| OutlineSymbol {
            name: name.to_string(),
            kind: "method".to_string(),
            detail: None,
            start_line: 2,
            end_line: 2,
            name_line: 2,
            children: Vec::new(),
        };
        let is_inherited = |text: &str, language| {
            let class = OutlineSymbol {
                name: "A".to_string(),
                kind: "class".to_string(),
                start_line: 1,
                end_line: 3,
                name_line: 1,
                children: vec![child("run")],
                ..child("A")
            };
            let code: Vec<String> = text.lines().map(str::to_string).collect();
            let symbols = [class];
            let found = Definition::find(&symbols, "run", 2).unwrap();
            found.may_be_inherited(&code, language)
        };
        assert!(is_inherited(
            "class A(Base):\n  def run(self): pass\n",
            Language::Python
        ));
        assert!(!is_inherited(
            "class A:\n  def run(self): pass\n",
            Language::Python
        ));
        assert!(is_inherited(
            "class A extends B {\n  run() {}\n}",
            Language::TypeScript
        ));
        assert!(!is_inherited(
            "class A {\n  run() {}\n}",
            Language::TypeScript
        ));
        assert!(is_inherited(
            "class A : public B {\n  void run();\n};",
            Language::Cpp
        ));
        assert!(!is_inherited("class A {\n  void run();\n};", Language::Cpp));
    }

    #[test]
    fn report_puts_the_certain_ones_first() {
        let unused = |name: &str, only_tests, notes: &[&'static str]| Unused {
            name: name.to_string(),
            kind: "fn".to_string(),
            path: "a.ts".to_string(),
            start_line: 1,
            end_line: 3,
            only_tests,
            notes: notes.to_vec(),
        };
        let mut summary = UnusedSummary {
            path: ".".to_string(),
            unused: vec![
                unused("a", false, &[]),
                unused("b", false, &[PUBLIC]),
                unused("c", true, &[]),
            ],
            files: 2,
            frequent: 4,
            ..UnusedSummary::default()
        };
        assert_eq!(
            format_unused_text(&summary),
            "Nothing uses these:\n  a.ts:1-3  fn a\n  a.ts:1-3  fn b  (public)\nOnly tests, benchmarks or examples use this:\n  \
             a.ts:1-3  fn c\npublic: other projects may still use it.\nNames not looked at: 4 that \
             several things have and that are used often.\n[status: complete | 2 files]"
        );
        summary.unused.clear();
        summary.notes.push("not enough time".to_string());
        assert!(
            format_unused_text(&summary).ends_with("[status: partial | 2 files | not enough time]")
        );
    }
}
