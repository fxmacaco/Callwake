//! Finds the files that depend on others, by looking at what they import.
//!
//! No language server answers that for a whole project, and compilers only by compiling it. This
//! reads the imports as text, without knowing aliases or search paths. When in doubt, a file counts
//! as a dependent: to check it as well only takes time, while leaving it out would hide an error.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Component, Path, PathBuf};

use serde_json::Value;
use toml_edit::{DocumentMut, Item, TableLike};

use crate::daemon::files::read_text_within;
use crate::daemon::root::{cargo_workspace_root, enclosing_checkout, has_any_manifest, Language};
use crate::tools::sources::read_source_files;

/// Longest text in quotes that can be the name of a module.
const MAX_SPECIFIER_BYTES: usize = 300;

/// Files that depend on others.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Dependents {
    /// Those that import a changed file come first, then those that import these, and so on.
    pub files: Vec<PathBuf>,
    /// The project is too large to look at all of its files.
    pub truncated: bool,
}

/// Returns the files that directly or indirectly depend on any of the `changed` ones, which may be
/// gone by now. All of them are in `workspace_root`, and in the same project as the changed file.
pub fn find_dependents(workspace_root: &Path, changed: &[PathBuf]) -> Dependents {
    let mut projects: BTreeMap<PathBuf, Vec<PathBuf>> = BTreeMap::new();
    for file in changed {
        let project = project_dir(file, workspace_root);
        projects.entry(project).or_default().push(file.clone());
    }
    let mut found = Dependents::default();
    for (project, changed) in projects {
        let part = Graph::read(&project, workspace_root, &changed).dependents_of(&changed);
        found.files.extend(part.files);
        found.truncated |= part.truncated;
    }
    found
}

/// Returns the files that import `file` themselves, as far as that can be told.
pub(crate) fn importers_of(workspace_root: &Path, file: &Path) -> Vec<PathBuf> {
    let project = project_dir(file, workspace_root);
    let graph = Graph::read(&project, workspace_root, &[file.to_path_buf()]);
    let users = graph.ids.get(file).map(|id| &graph.used_by[*id]);
    // The nodes behind the files are no files.
    let users: BTreeSet<&PathBuf> = users
        .into_iter()
        .flatten()
        .filter_map(|user| graph.files.get(*user))
        .collect();
    users.into_iter().cloned().collect()
}

/// Returns the relative imports that lead nowhere since the script `from` was moved to `to`: those
/// of `importers` that still have the old path, and those in the script itself. No server reports
/// them for plain JavaScript.
pub(crate) fn broken_script_imports(
    root: &Path,
    from: &Path,
    to: &Path,
    importers: &[PathBuf],
) -> Vec<(PathBuf, String)> {
    let is_script = |path: &Path| {
        let language = Language::from_path(path);
        matches!(language, Ok(Language::TypeScript | Language::JavaScript))
    };
    if !is_script(from) {
        return Vec::new();
    }
    let relative = |path: &Path| {
        let path = path.strip_prefix(root).unwrap_or(path);
        path.to_string_lossy().replace('\\', "/")
    };
    let without_index = |name: &str| name.strip_suffix("/index").unwrap_or(name).to_string();
    let target = |dir: &Path, import: &str| {
        let import = import.split(['?', '#']).next().unwrap_or_default();
        let path = normalize(&format!("{}/{import}", relative(dir)));
        without_index(&module_name(&path))
    };
    let old = without_index(&module_name(&relative(from)));
    let new = without_index(&module_name(&relative(to)));
    let mut broken = Vec::new();
    for file in importers.iter().chain([&to.to_path_buf()]) {
        let is_moved = file == to;
        let (Ok(text), Some(dir)) = (read_text_within(root, file), file.parent()) else {
            continue;
        };
        for import in script_imports(&text) {
            if !import.starts_with('.') {
                continue;
            }
            let leads_to = target(dir, &import);
            let is_broken = if is_moved {
                // It was found from the old place, and is not from the new one.
                let before = target(from.parent().unwrap_or(root), &import);
                before != old && exists_as_module(root, &before) && {
                    leads_to != before && !exists_as_module(root, &leads_to)
                }
            } else {
                leads_to == old && old != new
            };
            if is_broken {
                broken.push((file.clone(), import));
            }
        }
    }
    broken
}

/// Tells whether there is a script or another file for a module in `root`.
fn exists_as_module(root: &Path, name: &str) -> bool {
    let path = root.join(name);
    let has_script = |stem: &Path| {
        let extensions = ["ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs", "d.ts"];
        extensions.iter().any(|extension| {
            let mut path = stem.as_os_str().to_os_string();
            path.push(".");
            path.push(extension);
            Path::new(&path).is_file()
        })
    };
    path.is_file() || has_script(&path) || has_script(&path.join("index"))
}

/// Returns the directory to search for dependents of `file`: the checkout that it belongs to, or
/// else the outermost directory with a manifest. A workspace may consist of unrelated projects.
pub fn project_dir(file: &Path, workspace_root: &Path) -> PathBuf {
    let dir = file.parent().unwrap_or(file);
    let is_inside = |dir: &&Path| dir.starts_with(workspace_root);
    if let Some(checkout) = enclosing_checkout(dir).filter(is_inside) {
        return checkout.to_path_buf();
    }
    let within = dir.ancestors().take_while(is_inside);
    let outermost = within.filter(|dir| has_any_manifest(dir)).last();
    outermost.unwrap_or(workspace_root).to_path_buf()
}

/// What one file says about others.
#[derive(Debug, Default)]
struct Scan {
    /// Names as they are written in the file, in the notation of its language.
    imports: Vec<String>,
    /// Java: the package of the file.
    package: String,
    /// Java: names that may be classes, which do not have to be imported in the same package.
    mentions: HashSet<String>,
    /// TypeScript: everything in the file can be used anywhere without an import.
    is_ambient: bool,
}

impl Scan {
    fn of(language: Language, text: &str) -> Self {
        let mut scan = Self::default();
        match language {
            Language::TypeScript | Language::JavaScript => {
                scan.imports = script_imports(text);
                scan.is_ambient = language == Language::TypeScript && !is_module(text);
            }
            Language::Python => scan.imports = python_imports(text),
            Language::Go => scan.imports = go_imports(text),
            // The compiler checks whole packages, and their manifests tell what they depend on.
            Language::Rust => {}
            Language::Java => {
                for line in text.lines().map(str::trim) {
                    let name = |keyword: &str| {
                        let rest = line.strip_prefix(keyword)?.strip_prefix(' ')?;
                        Some(rest.split(';').next()?.trim().to_string())
                    };
                    if let Some(package) = name("package") {
                        scan.package = package;
                    } else if let Some(import) = name("import") {
                        let class = import.strip_prefix("static ").unwrap_or(&import);
                        scan.imports.push(class.trim().to_string());
                    }
                }
                let words = text.split(|c: char| !c.is_alphanumeric() && c != '_' && c != '$');
                let classes = words.filter(|word| word.starts_with(char::is_uppercase));
                scan.mentions = classes.map(str::to_string).collect();
            }
            Language::C | Language::Cpp => scan.imports = c_includes(text),
        }
        scan
    }
}

/// Returns the names of modules in `import`, `export ... from`, `require` and the like.
fn script_imports(text: &str) -> Vec<String> {
    /// Functions whose first argument is a module.
    const CALLS: &[&str] = &[
        "import",
        "require",
        "resolve",
        "mock",
        "unmock",
        "doMock",
        "importActual",
        "importMock",
        "requireActual",
        "requireMock",
    ];
    let ends_with_word = |text: &str, word: &str| {
        text.strip_suffix(word).is_some_and(|rest| {
            !rest.ends_with(|c: char| c.is_alphanumeric() || matches!(c, '_' | '$'))
        })
    };
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(at) = text[from..].find(['"', '\'']).map(|at| from + at) {
        let start = at + 1;
        let quote = char::from(text.as_bytes()[at]);
        let Some(length) = text[start..].find([quote, '\n']) else {
            break;
        };
        let end = start + length;
        if !text[end..].starts_with(quote) {
            // An apostrophe in a comment, for example.
            from = start;
            continue;
        }
        from = end + 1;
        let before = text[..at].trim_end();
        let is_module = ["from", "import"]
            .iter()
            .any(|word| ends_with_word(before, word))
            || before.strip_suffix('(').is_some_and(|before| {
                let before = before.trim_end();
                CALLS.iter().any(|call| ends_with_word(before, call))
            })
            || before.ends_with("<reference path=");
        if is_module && length > 0 && length <= MAX_SPECIFIER_BYTES {
            found.push(text[start..end].to_string());
        }
    }
    found
}

/// Returns true unless a script defines nothing but global names.
fn is_module(text: &str) -> bool {
    text.lines().map(str::trim_start).any(|line| {
        let starts_with = |word: &str| {
            line.strip_prefix(word)
                .is_some_and(|rest| !rest.starts_with(|c: char| c.is_alphanumeric() || c == '_'))
        };
        starts_with("import")
            || starts_with("export")
            || line.contains("require(")
            || line.contains("module.exports")
    })
}

/// Returns modules in dotted notation, including the names imported from them, because these may be
/// modules as well.
fn python_imports(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        let code = |line: &str| {
            line.split('#')
                .next()
                .unwrap_or_default()
                .trim()
                .to_string()
        };
        let mut line = code(line);
        if let Some(names) = line.strip_prefix("import ") {
            let modules = names.split(',').filter_map(|name| {
                let module = name.split_whitespace().next()?;
                Some(module.to_string())
            });
            found.extend(modules);
        } else if line.starts_with("from ") {
            // The names may continue on the next lines.
            while (line.contains('(') && !line.contains(')')) || line.ends_with('\\') {
                let Some(next) = lines.next() else {
                    break;
                };
                if line.ends_with('\\') {
                    line.pop();
                }
                line = format!("{line} {}", code(next));
            }
            let Some((module, names)) = line["from ".len()..].split_once(" import") else {
                continue;
            };
            let module = module.trim();
            found.push(module.to_string());
            for name in names.split(['(', ')', ',']) {
                let Some(name) = name.split_whitespace().next().filter(|name| *name != "*") else {
                    continue;
                };
                let dot = if module.ends_with('.') { "" } else { "." };
                found.push(format!("{module}{dot}{name}"));
            }
        }
    }
    found
}

fn go_imports(text: &str) -> Vec<String> {
    let quoted = |line: &str| Some(line.split('"').nth(1)?.to_string());
    let mut found = Vec::new();
    let mut in_block = false;
    for line in text.lines().map(str::trim) {
        if in_block {
            in_block = !line.starts_with(')');
            found.extend(quoted(line));
        } else if let Some(rest) = line.strip_prefix("import") {
            in_block = rest.trim_start().starts_with('(') && !rest.contains(')');
            found.extend(quoted(rest));
        }
    }
    found
}

pub(crate) fn c_includes(text: &str) -> Vec<String> {
    let include = |line: &str| {
        let directive = line.trim_start().strip_prefix('#')?.trim_start();
        let rest = directive.strip_prefix("include")?.trim_start();
        let end = if rest.starts_with('<') { '>' } else { '"' };
        let name = rest.strip_prefix(['<', '"'])?.split(end).next()?;
        Some(name.replace('\\', "/"))
    };
    text.lines().filter_map(include).collect()
}

/// Names of files by which they are imported, without the extension: `src/price` for
/// `src/price.ts`, and `src` for `src/index.ts`.
#[derive(Default)]
struct Names {
    /// By the whole path within the project.
    by_path: HashMap<String, Vec<usize>>,
    /// By the last part of it.
    by_end: HashMap<String, Vec<(String, usize)>>,
}

impl Names {
    fn add(&mut self, path: &str, node: usize) {
        self.by_path.entry(path.to_string()).or_default().push(node);
        let end = path.rsplit('/').next().unwrap_or(path);
        let entries = self.by_end.entry(end.to_string()).or_default();
        entries.push((path.to_string(), node));
    }

    fn at(&self, path: &str) -> &[usize] {
        self.by_path.get(path).map_or(&[], Vec::as_slice)
    }

    /// Returns the files whose path ends with as much of `path` as that of any other, and at least
    /// with `min_parts` of it.
    fn ending_with(&self, path: &str, min_parts: usize) -> Vec<usize> {
        let end = path.rsplit('/').next().unwrap_or(path);
        let common = |candidate: &str| {
            let pairs = candidate.rsplit('/').zip(path.rsplit('/'));
            pairs.take_while(|(a, b)| a == b).count()
        };
        let candidates = self.by_end.get(end).map_or(&[][..], Vec::as_slice);
        let best = candidates.iter().map(|(path, _)| common(path)).max();
        let best = best.unwrap_or_default().max(min_parts);
        candidates
            .iter()
            .filter(|(path, _)| common(path) == best)
            .map(|(_, node)| *node)
            .collect()
    }
}

/// Which files use which others. Besides files, there are nodes for things that consist of several,
/// such as packages.
struct Graph {
    root: PathBuf,
    /// The nodes from here on are no files.
    files: Vec<PathBuf>,
    ids: HashMap<PathBuf, usize>,
    /// The nodes that use a node.
    used_by: Vec<Vec<usize>>,
    truncated: bool,
}

impl Graph {
    /// Reads all source files in `root`. The `changed` ones that are missing count as well, since
    /// others may still import them.
    fn read(root: &Path, workspace_root: &Path, changed: &[PathBuf]) -> Self {
        let (found, scans) = read_source_files(root, workspace_root, |path, text| {
            Language::from_path(path).map_or_else(|_| Scan::default(), |lang| Scan::of(lang, &text))
        });
        let mut files = found.files;
        let mut scans = scans;
        let known: HashSet<&PathBuf> = files.iter().collect();
        let missing: Vec<_> = changed
            .iter()
            .filter(|file| !known.contains(file) && Language::from_path(file).is_ok())
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        scans.extend(missing.iter().map(|_| Scan::default()));
        files.extend(missing);

        let mut graph = Self {
            root: root.to_path_buf(),
            ids: files.iter().cloned().zip(0..).collect(),
            used_by: vec![Vec::new(); files.len()],
            files,
            truncated: found.truncated,
        };
        graph.link_scripts(&scans);
        graph.link_python(&scans);
        graph.link_go(&scans);
        graph.link_rust();
        graph.link_java(&scans);
        graph.link_c(&scans);
        graph
    }

    fn dependents_of(&self, changed: &[PathBuf]) -> Dependents {
        let changed: Vec<usize> = changed
            .iter()
            .filter_map(|file| self.ids.get(file).copied())
            .collect();
        let mut distance: Vec<Option<usize>> = vec![None; self.used_by.len()];
        let mut queue: VecDeque<usize> = VecDeque::new();
        for node in &changed {
            distance[*node] = Some(0);
            queue.push_back(*node);
        }
        while let Some(node) = queue.pop_front() {
            let next = distance[node].unwrap_or_default() + 1;
            for user in &self.used_by[node] {
                if distance[*user].is_none() {
                    distance[*user] = Some(next);
                    queue.push_back(*user);
                }
            }
        }
        let mut found: Vec<(usize, &PathBuf)> = self
            .files
            .iter()
            .zip(&distance)
            .filter_map(|(file, distance)| Some(((*distance)?, file)))
            .filter(|(distance, _)| *distance > 0)
            .collect();
        found.sort();
        Dependents {
            files: found.into_iter().map(|(_, file)| file.clone()).collect(),
            truncated: self.truncated,
        }
    }

    fn link(&mut self, user: usize, used: usize) {
        if user != used {
            self.used_by[used].push(user);
        }
    }

    fn add_node(&mut self) -> usize {
        self.used_by.push(Vec::new());
        self.used_by.len() - 1
    }

    /// Returns the files of any of the `languages`.
    fn files_in(&self, languages: &[Language]) -> Vec<(usize, PathBuf)> {
        let is_one =
            |file: &PathBuf| Language::from_path(file).is_ok_and(|l| languages.contains(&l));
        let files = self.files.iter().enumerate();
        files
            .filter(|(_, file)| is_one(file))
            .map(|(id, file)| (id, file.clone()))
            .collect()
    }

    /// Returns the path within the project, with forward slashes.
    fn relative(&self, path: &Path) -> String {
        let path = path.strip_prefix(&self.root).unwrap_or(path);
        path.to_string_lossy().replace('\\', "/")
    }

    /// Looks for the closest directory around `file` for which `read` returns something. `known`
    /// contains the answers for directories.
    fn closest<T: Clone>(
        &self,
        file: &Path,
        known: &mut HashMap<PathBuf, Option<T>>,
        read: impl Fn(&Path) -> Option<T>,
    ) -> Option<T> {
        let dirs = file.ancestors().skip(1);
        for dir in dirs.take_while(|dir| dir.starts_with(&self.root)) {
            let answer = known.entry(dir.to_path_buf()).or_insert_with(|| read(dir));
            if answer.is_some() {
                return answer.clone();
            }
        }
        None
    }

    fn link_scripts(&mut self, scans: &[Scan]) {
        let files = self.files_in(&[Language::TypeScript, Language::JavaScript]);
        let mut names = Names::default();
        let mut manifests = HashMap::new();
        let mut packages: HashMap<String, usize> = HashMap::new();
        let ambient = self.add_node();
        for (id, file) in &files {
            let name = module_name(&self.relative(file));
            names.add(&name, *id);
            if let Some(dir) = name.strip_suffix("/index") {
                names.add(dir, *id);
            }
            // Anything in a package can be part of what it exports.
            let package = self.closest(file, &mut manifests, |dir| {
                let manifest = read_text_within(&self.root, &dir.join("package.json")).ok()?;
                let manifest: Value = serde_json::from_str(&manifest).ok()?;
                Some(manifest["name"].as_str().unwrap_or_default().to_string())
            });
            if let Some(package) = package.filter(|name| !name.is_empty()) {
                let node = match packages.get(&package) {
                    Some(node) => *node,
                    None => self.add_node(),
                };
                packages.insert(package, node);
                self.link(node, *id);
            }
            if scans[*id].is_ambient {
                self.link(ambient, *id);
            }
            self.link(*id, ambient);
        }
        for (id, file) in &files {
            let dir = self.relative(file.parent().unwrap_or(file));
            for import in &scans[*id].imports {
                let import = import.split(['?', '#']).next().unwrap_or_default();
                let used = if import.starts_with('.') {
                    let path = normalize(&format!("{dir}/{import}"));
                    // `./price.service` has no extension.
                    let mut used = names.at(&path).to_vec();
                    used.extend(names.at(&module_name(&path)));
                    used
                } else if let Some(package) = package_in(import, &packages) {
                    vec![package]
                } else {
                    // An alias such as `@/lib/price`, or a package from elsewhere.
                    names.ending_with(&module_name(import), 1)
                };
                for used in used {
                    self.link(*id, used);
                }
            }
        }
    }

    fn link_python(&mut self, scans: &[Scan]) {
        let files = self.files_in(&[Language::Python]);
        let mut names = Names::default();
        for (id, file) in &files {
            let path = self.relative(file);
            let name = path
                .rsplit_once('.')
                .map_or(path.as_str(), |(name, _)| name);
            names.add(name.strip_suffix("/__init__").unwrap_or(name), *id);
        }
        for (id, file) in &files {
            let dir = self.relative(file.parent().unwrap_or(file));
            let mut used = Vec::new();
            for import in &scans[*id].imports {
                let module = import.trim_start_matches('.');
                let level = import.len() - module.len();
                let module = module.replace('.', "/");
                if level > 0 {
                    let up = "../".repeat(level - 1);
                    used.extend(names.at(&normalize(&format!("{dir}/{up}{module}"))));
                    continue;
                }
                // Importing `a.b.c` also runs `a` and `a.b`.
                let ends = module.match_indices('/').map(|(at, _)| at);
                for end in ends.chain([module.len()]) {
                    let part = &module[..end];
                    let beside = names.at(&normalize(&format!("{dir}/{part}")));
                    if beside.is_empty() {
                        used.extend(names.ending_with(part, part.split('/').count()));
                    } else {
                        used.extend(beside);
                    }
                }
            }
            // Loaded by pytest without an import.
            for dir in file.ancestors().skip(1) {
                if !dir.starts_with(&self.root) {
                    break;
                }
                used.extend(names.at(&self.relative(&dir.join("conftest"))));
            }
            for used in used {
                self.link(*id, used);
            }
        }
    }

    fn link_go(&mut self, scans: &[Scan]) {
        let files = self.files_in(&[Language::Go]);
        let mut packages: HashMap<PathBuf, usize> = HashMap::new();
        let mut modules = HashMap::new();
        let mut module_dirs: HashMap<String, PathBuf> = HashMap::new();
        for (id, file) in &files {
            let dir = file.parent().unwrap_or(file);
            let package = match packages.get(dir) {
                Some(package) => *package,
                None => self.add_node(),
            };
            packages.insert(dir.to_path_buf(), package);
            self.link(*id, package);
            // Nothing can use what is only compiled for tests.
            if !file.to_string_lossy().ends_with("_test.go") {
                self.link(package, *id);
            }
            let module = self.closest(file, &mut modules, |dir| {
                let manifest = read_text_within(&self.root, &dir.join("go.mod")).ok()?;
                let mut lines = manifest.lines();
                let name = lines.find_map(|line| line.trim().strip_prefix("module "))?;
                Some((name.trim().trim_matches('"').to_string(), dir.to_path_buf()))
            });
            module_dirs.extend(module);
        }
        for (id, _) in &files {
            for import in &scans[*id].imports {
                let ends = import.match_indices('/').map(|(at, _)| at);
                let dir = ends.chain([import.len()]).rev().find_map(|end| {
                    let dir = module_dirs.get(&import[..end])?;
                    let rest = import[end..].split('/').filter(|part| !part.is_empty());
                    Some(rest.fold(dir.clone(), |dir, part| dir.join(part)))
                });
                if let Some(package) = dir.and_then(|dir| packages.get(&dir)) {
                    self.link(*id, *package);
                }
            }
        }
    }

    fn link_rust(&mut self) {
        let files = self.files_in(&[Language::Rust]);
        let mut manifests = HashMap::new();
        let mut packages: HashMap<PathBuf, usize> = HashMap::new();
        for (id, file) in &files {
            let dir = self.closest(file, &mut manifests, |dir| {
                let manifest = read_text_within(&self.root, &dir.join("Cargo.toml")).ok()?;
                let manifest = manifest.parse::<DocumentMut>().ok()?;
                manifest.contains_key("package").then(|| dir.to_path_buf())
            });
            let Some(dir) = dir else {
                continue;
            };
            let package = match packages.get(&dir) {
                Some(package) => *package,
                None => self.add_node(),
            };
            packages.insert(dir, package);
            self.link(*id, package);
            self.link(package, *id);
        }
        for (dir, package) in &packages {
            for used in local_crates(dir, &self.root) {
                if let Some(used) = packages.get(&used) {
                    self.link(*package, *used);
                }
            }
        }
    }

    fn link_java(&mut self, scans: &[Scan]) {
        let files = self.files_in(&[Language::Java]);
        let mut packages: HashMap<&str, HashMap<String, Vec<usize>>> = HashMap::new();
        for (id, file) in &files {
            let class = file.file_stem().unwrap_or_default().to_string_lossy();
            let classes = packages.entry(&scans[*id].package).or_default();
            classes.entry(class.into_owned()).or_default().push(*id);
        }
        for (id, _) in &files {
            let scan = &scans[*id];
            let mut used: Vec<usize> = Vec::new();
            let mentioned = |package: &str| {
                let classes = packages.get(package).into_iter().flatten();
                classes
                    .filter(|(class, _)| scan.mentions.contains(*class))
                    .flat_map(|(_, files)| files.iter().copied())
                    .collect::<Vec<_>>()
            };
            used.extend(mentioned(&scan.package));
            for import in &scan.imports {
                let name = import.strip_suffix(".*").unwrap_or(import);
                if name != import {
                    used.extend(mentioned(name));
                }
                // The end may be a member or a class within another one.
                let mut rest = name;
                while let Some((package, class)) = rest.rsplit_once('.') {
                    let classes = packages.get(package);
                    if let Some(files) = classes.and_then(|classes| classes.get(class)) {
                        used.extend(files);
                        break;
                    }
                    rest = package;
                }
            }
            for used in used {
                self.link(*id, used);
            }
        }
    }

    fn link_c(&mut self, scans: &[Scan]) {
        let files = self.files_in(&[Language::C, Language::Cpp]);
        let mut names = Names::default();
        for (id, file) in &files {
            names.add(&self.relative(file), *id);
        }
        for (id, file) in &files {
            let dir = self.relative(file.parent().unwrap_or(file));
            for include in &scans[*id].imports {
                let beside = names.at(&normalize(&format!("{dir}/{include}")));
                let used = if beside.is_empty() {
                    let path = normalize(include);
                    names.ending_with(&path, path.split('/').count())
                } else {
                    beside.to_vec()
                };
                for used in used {
                    self.link(*id, used);
                }
            }
        }
    }
}

/// Returns `path` without the extension of a script, which imports may or may not contain.
fn module_name(path: &str) -> String {
    const EXTENSIONS: &[&str] = &[
        ".d.ts", ".d.mts", ".d.cts", ".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs",
    ];
    let mut names = EXTENSIONS.iter().filter_map(|end| path.strip_suffix(end));
    names.next().unwrap_or(path).to_string()
}

/// Returns the package of the project that `import` leads to.
fn package_in(import: &str, packages: &HashMap<String, usize>) -> Option<usize> {
    let ends = import.match_indices('/').map(|(at, _)| at);
    let mut names = ends.chain([import.len()]).rev().map(|end| &import[..end]);
    names.find_map(|name| packages.get(name).copied())
}

/// Resolves `.` and `..` in a path with forward slashes.
fn normalize(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    parts.join("/")
}

/// Returns the directories of the crates that the manifest in `dir` names by their path.
fn local_crates(dir: &Path, root: &Path) -> Vec<PathBuf> {
    let read = |dir: &Path| {
        let manifest = read_text_within(root, &dir.join("Cargo.toml")).ok()?;
        manifest.parse::<DocumentMut>().ok()
    };
    let Some(manifest) = read(dir) else {
        return Vec::new();
    };
    let workspace_dir = cargo_workspace_root(dir);
    let workspace = read(&workspace_dir);
    let shared = workspace.as_ref().and_then(|manifest| {
        manifest
            .get("workspace")?
            .get("dependencies")?
            .as_table_like()
    });

    let mut tables: Vec<&dyn TableLike> = vec![manifest.as_table()];
    let targets = manifest.get("target").and_then(Item::as_table_like);
    let targets = targets.into_iter().flat_map(TableLike::iter);
    tables.extend(targets.filter_map(|(_, target)| target.as_table_like()));
    let path_in = |entry: &Item, dir: &Path| {
        let path = entry.get("path")?.as_str()?;
        Some(resolve(&dir.join(path)))
    };
    let kinds = ["dependencies", "dev-dependencies", "build-dependencies"];
    tables
        .iter()
        .flat_map(|table| {
            kinds
                .iter()
                .filter_map(|kind| table.get(kind)?.as_table_like())
        })
        .flat_map(TableLike::iter)
        .filter_map(|(name, entry)| {
            path_in(entry, dir).or_else(|| path_in(shared?.get(name)?, &workspace_dir))
        })
        .collect()
}

/// Resolves `.` and `..` without looking at the disk.
fn resolve(path: &Path) -> PathBuf {
    let mut resolved = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            part => resolved.push(part),
        }
    }
    resolved
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// Creates the files, and returns what depends on `changed`, separated by spaces.
    fn dependents(files: &[(&str, &str)], changed: &str) -> String {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        for (name, text) in files {
            let path = root.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        let changed = changed
            .split('/')
            .fold(root.clone(), |dir, part| dir.join(part));
        let found = find_dependents(&root, &[changed]);
        assert!(!found.truncated);
        let names = found.files.iter().map(|file| {
            let name = file.strip_prefix(&root).unwrap().to_string_lossy();
            name.replace('\\', "/")
        });
        names.collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn scripts_are_followed_through_every_kind_of_import() {
        let files = [
            ("package.json", "{}"),
            ("src/price.ts", "export const price = 1;"),
            ("src/lib/index.ts", "export * from '../price.js';"),
            ("src/a.ts", "import { price } from \"./lib\"; // don't"),
            ("src/b.tsx", "export const p = await import('./price');"),
            ("src/c.cjs", "const { price } = require(\"./price\")"),
            ("src/d.ts", "import {\n  price,\n} from '@/price';"),
            ("src/e.test.ts", "vi.mock('./price');\nimport './setup';"),
            ("src/f.ts", "import type { P } from './price.types';"),
            ("src/g.ts", "export const text = 'price';"),
            ("other/price.ts", "export {};"),
        ];
        assert_eq!(
            dependents(&files, "src/price.ts"),
            "src/b.tsx src/c.cjs src/d.ts src/e.test.ts src/lib/index.ts src/a.ts"
        );
        assert_eq!(dependents(&files, "src/a.ts"), "");
        // Deleted, but still imported.
        assert_eq!(dependents(&files, "src/setup.ts"), "src/e.test.ts");
        assert_eq!(dependents(&files, "src/price.types.ts"), "src/f.ts");
    }

    #[test]
    fn packages_and_global_scripts_reach_everything_that_may_use_them() {
        let files = [
            ("package.json", "{ \"workspaces\": [\"packages/*\"] }"),
            ("packages/core/package.json", "{ \"name\": \"@acme/core\" }"),
            ("packages/core/src/tax.ts", "export const tax = 1;"),
            ("packages/app/package.json", "{ \"name\": \"app\" }"),
            ("packages/app/a.ts", "import { tax } from '@acme/core';"),
            ("packages/app/b.ts", "import '@acme/core/tax';"),
            ("packages/app/c.ts", "import '@acme/corelib';"),
        ];
        assert_eq!(
            dependents(&files, "packages/core/src/tax.ts"),
            "packages/app/a.ts packages/app/b.ts"
        );

        let files = [
            ("globals.d.ts", "declare const VERSION: string;\n"),
            ("a.ts", "export const v = VERSION;"),
        ];
        assert_eq!(dependents(&files, "globals.d.ts"), "a.ts");
        assert_eq!(dependents(&files, "a.ts"), "");
    }

    #[test]
    fn python_modules_are_found_by_their_path() {
        let files = [
            ("app/__init__.py", ""),
            ("app/core/__init__.py", "from .price import total"),
            ("app/core/price.py", "import os, app.log as log\n"),
            ("app/log.py", ""),
            (
                "app/a.py",
                "from app.core import (\n    price,  # used\n    x,\n)\n",
            ),
            ("app/b.py", "from .core import total"),
            ("app/c.py", "from . import log"),
            ("price.py", ""),
            ("main.py", "import price\n"),
            ("tests/conftest.py", ""),
            ("tests/test_a.py", "from app.a import run"),
        ];
        assert_eq!(
            dependents(&files, "app/core/price.py"),
            "app/a.py app/core/__init__.py app/b.py tests/test_a.py"
        );
        assert_eq!(dependents(&files, "price.py"), "main.py");
        assert_eq!(dependents(&files, "tests/conftest.py"), "tests/test_a.py");
        assert_eq!(
            dependents(&files, "app/log.py"),
            "app/c.py app/core/price.py app/a.py app/core/__init__.py app/b.py tests/test_a.py"
        );
    }

    #[test]
    fn go_packages_consist_of_all_files_in_a_directory() {
        let files = [
            ("go.mod", "module example.com/shop\n\ngo 1.25\n"),
            ("price/price.go", "package price\n"),
            ("price/tax.go", "package price\n"),
            ("price/price_test.go", "package price\n"),
            (
                "main.go",
                "package main\nimport (\n\t\"fmt\"\n\tp \"example.com/shop/price\"\n)\n",
            ),
            (
                "tool/tool.go",
                "package tool\nimport \"example.org/price\"\n",
            ),
        ];
        assert_eq!(
            dependents(&files, "price/price.go"),
            "main.go price/price_test.go price/tax.go"
        );
        assert_eq!(dependents(&files, "price/price_test.go"), "");
    }

    #[test]
    fn crates_depend_on_each_other_by_their_manifests() {
        let package = |name: &str, rest: &str| format!("[package]\nname = \"{name}\"\n{rest}");
        let base = package("base", "");
        let app = package("app", "[dependencies]\nbase = { path = \"../base\" }\n");
        let tool = package("tool", "[dev-dependencies]\napp.workspace = true\n");
        let other = package("other", "");
        let files = [
            (
                "Cargo.toml",
                "[workspace]\nmembers = [\"*\"]\n[workspace.dependencies]\napp = { path = \"app\" }\n",
            ),
            ("base/Cargo.toml", base.as_str()),
            ("base/src/lib.rs", ""),
            ("app/Cargo.toml", app.as_str()),
            ("app/src/lib.rs", ""),
            ("tool/Cargo.toml", tool.as_str()),
            ("tool/tests/all.rs", ""),
            ("other/Cargo.toml", other.as_str()),
            ("other/src/lib.rs", ""),
        ];
        assert_eq!(
            dependents(&files, "base/src/lib.rs"),
            "app/src/lib.rs tool/tests/all.rs"
        );
        assert_eq!(dependents(&files, "app/src/lib.rs"), "tool/tests/all.rs");
    }

    #[test]
    fn java_classes_and_headers_are_found_by_their_names() {
        let files = [
            ("src/a/Price.java", "package a;\npublic class Price {}"),
            ("src/a/Cart.java", "package a;\nclass Cart { Price p; }"),
            ("src/a/Other.java", "package a;\nclass Other {}"),
            (
                "src/b/One.java",
                "package b;\nimport a.Price;\nclass One {}",
            ),
            (
                "src/b/Two.java",
                "package b;\nimport a.*;\nclass Two { Price p; }",
            ),
            (
                "src/b/Three.java",
                "package b;\nimport static a.Price.of;\n",
            ),
            ("src/b/Four.java", "package b;\nclass Four { Price p; }"),
        ];
        assert_eq!(
            dependents(&files, "src/a/Price.java"),
            "src/a/Cart.java src/b/One.java src/b/Three.java src/b/Two.java"
        );

        let files = [
            ("include/shop/price.h", "#pragma once"),
            ("src/tax.h", "#include <shop/price.h>"),
            ("src/main.c", "#include <stdio.h>\n#  include \"tax.h\""),
            ("src/price.h", ""),
        ];
        assert_eq!(
            dependents(&files, "include/shop/price.h"),
            "src/tax.h src/main.c"
        );
    }

    #[test]
    fn unrelated_projects_in_one_directory_are_left_alone() {
        let files = [
            ("one/package.json", "{}"),
            ("one/a.ts", "export {};"),
            ("one/b.ts", "import './a';"),
            ("two/package.json", "{}"),
            ("two/c.ts", "import '../one/a';"),
        ];
        assert_eq!(dependents(&files, "one/a.ts"), "one/b.ts");
    }
}
