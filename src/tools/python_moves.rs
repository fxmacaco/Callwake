//! Works out how the imports of a Python project have to change when a module gets another place.
//!
//! Not every language server for Python knows that. Imports are found line by line, like everywhere
//! else in [`crate::tools::dependents`], and whatever this misses is found by the check afterwards.

use std::path::Path;

use crate::daemon::root::Language;
use crate::lsp::masking::mask_non_code;
use crate::tools::rename::{find_word, is_word_char};

/// A module that gets another place. All paths are relative to the project, with forward slashes.
pub(crate) struct MovedModule {
    /// Parts of the old path without the extension.
    old: Vec<String>,
    new: Vec<String>,
}

/// One import statement, which may take several lines.
struct Statement<'a> {
    /// Offsets of the statement without its indentation and line break.
    start: usize,
    end: usize,
    kind: Kind<'a>,
}

enum Kind<'a> {
    /// `import a.b, c as d`, with the offset and text of each part.
    Import(Vec<(usize, &'a str)>),
    /// `from module import names`, with the offset of the module.
    From(usize, &'a str, Vec<&'a str>),
}

impl MovedModule {
    /// Returns `None` for what is no module that others import by its name.
    pub fn new(old: &str, new: &str) -> Option<Self> {
        let parts = |path: &str| {
            let stem = Path::new(path).with_extension("");
            let stem = stem.to_string_lossy().replace('\\', "/");
            let parts: Vec<String> = stem.split('/').map(str::to_string).collect();
            let is_module = parts.last().is_some_and(|name| name != "__init__");
            is_module.then_some(parts)
        };
        Some(Self {
            old: parts(old)?,
            new: parts(new)?,
        })
    }

    /// Returns the new text of the file at `path`, and how many places changed. `path` is where the
    /// file was before, which may be the module itself.
    pub fn update(&self, path: &str, text: &str) -> (String, usize) {
        let code = mask_non_code(text, Language::Python);
        let mut package: Vec<String> = path.split('/').map(str::to_string).collect();
        package.pop();
        let is_moved = Self::new(path, path).is_some_and(|own| own.old == self.old);
        let mut changes: Vec<(usize, usize, String)> = Vec::new();
        // Names by which the module is used after `import a.b`.
        let mut full_names: Vec<(String, String)> = Vec::new();
        for statement in statements(&code) {
            match statement.kind {
                Kind::Import(parts) => {
                    for (at, part) in parts {
                        let module = part.split_whitespace().next().unwrap_or_default();
                        let Some(new) = self.absolute(module) else {
                            continue;
                        };
                        changes.push((at, at + module.len(), new.clone()));
                        if module == part.trim() {
                            full_names.push((module.to_string(), new));
                        }
                    }
                }
                Kind::From(at, module, names) => {
                    let end = at + module.len();
                    if is_moved {
                        // Relative to another place from now on.
                        if let Some(new) = self.seen_from_new_place(module, &package) {
                            changes.push((at, end, new));
                        }
                    } else if let Some(new) = self.imported(module, &package) {
                        changes.push((at, end, new));
                    } else if let Some((name, new)) = self.imported_from(module, &names, &package) {
                        let indent = text[..statement.start].rsplit('\n').next();
                        let indent = indent.unwrap_or_default();
                        let rest: Vec<&str> = names
                            .iter()
                            .filter(|other| **other != name)
                            .copied()
                            .collect();
                        let mut lines = Vec::new();
                        if !rest.is_empty() {
                            lines.push(format!("from {module} import {}", rest.join(", ")));
                        }
                        lines.push(new);
                        let line_break = if text.contains("\r\n") { "\r\n" } else { "\n" };
                        let lines = lines.join(&format!("{line_break}{indent}"));
                        changes.push((statement.start, statement.end, lines));
                    }
                }
            }
        }
        for (old, new) in full_names {
            for at in find_word(&code, &old) {
                let end = at + old.len();
                let is_part = code[..at].ends_with('.') || !code[end..].starts_with('.');
                let is_import = changes
                    .iter()
                    .any(|(start, end, _)| (*start..*end).contains(&at));
                if !is_part && !is_import {
                    changes.push((at, end, new.clone()));
                }
            }
        }
        changes.sort();
        let mut updated = String::with_capacity(text.len());
        let mut done = 0;
        for (start, end, new) in &changes {
            updated.push_str(&text[done..*start]);
            updated.push_str(new);
            done = *end;
        }
        updated.push_str(&text[done..]);
        (updated, changes.len())
    }

    /// Returns the new name of `module` if that is the absolute name of the moved one. The
    /// directory in which Python looks for modules may be any.
    fn absolute(&self, module: &str) -> Option<String> {
        let parts: Vec<&str> = module.split('.').collect();
        let base = self.old.len().checked_sub(parts.len())?;
        if module.is_empty() || self.old[base..] != parts[..] {
            return None;
        }
        // The new place may be outside of that directory, which the check notices.
        let new = self
            .new
            .strip_prefix(&self.old[..base])
            .unwrap_or(&self.new);
        Some(new.join("."))
    }

    /// Returns what a relative import in `package` leads to.
    fn resolved(module: &str, package: &[String]) -> Option<Vec<String>> {
        let name = module.trim_start_matches('.');
        let level = module.len() - name.len();
        let base = package.len().checked_sub(level.checked_sub(1)?)?;
        let mut parts = package[..base].to_vec();
        parts.extend(
            name.split('.')
                .filter(|part| !part.is_empty())
                .map(str::to_string),
        );
        Some(parts)
    }

    /// Returns how `package` imports `target` relatively.
    fn relative(target: &[String], package: &[String]) -> String {
        let common = target.iter().zip(package);
        let common = common.take_while(|(a, b)| a == b).count();
        let dots = ".".repeat(package.len() - common + 1);
        format!("{dots}{}", target[common..].join("."))
    }

    /// Returns the new name for `from module import ...` if `module` is the moved one.
    fn imported(&self, module: &str, package: &[String]) -> Option<String> {
        if !module.starts_with('.') {
            return self.absolute(module);
        }
        (Self::resolved(module, package)? == self.old).then(|| Self::relative(&self.new, package))
    }

    /// Returns the statement that replaces the one of `names` which is the moved module, with that
    /// name.
    fn imported_from<'a>(
        &self,
        module: &str,
        names: &[&'a str],
        package: &[String],
    ) -> Option<(&'a str, String)> {
        let (old_name, old_package) = self.old.split_last()?;
        let (new_name, new_package) = self.new.split_last()?;
        let parent = Self {
            old: old_package.to_vec(),
            new: new_package.to_vec(),
        };
        let from = if module.starts_with('.') {
            let is_parent = Self::resolved(module, package)? == old_package;
            is_parent.then(|| Self::relative(new_package, package))?
        } else {
            parent.absolute(module)?
        };
        let name = names
            .iter()
            .find(|name| name.split_whitespace().next() == Some(old_name))?;
        let alias = name.split_whitespace().nth(2);
        // The code goes on with the old name.
        let new = match alias {
            Some(alias) => format!("{new_name} as {alias}"),
            None if new_name != old_name => format!("{new_name} as {old_name}"),
            None => new_name.clone(),
        };
        let statement = if from.is_empty() {
            format!("import {new}")
        } else {
            format!("from {from} import {new}")
        };
        Some((name, statement))
    }

    /// Returns the new name of what the moved module itself imports relatively.
    fn seen_from_new_place(&self, module: &str, package: &[String]) -> Option<String> {
        if !module.starts_with('.') {
            return None;
        }
        let target = Self::resolved(module, package)?;
        let new_package = &self.new[..self.new.len() - 1];
        let new = Self::relative(&target, new_package);
        (new != module).then_some(new)
    }
}

/// Finds the import statements in `code`, which has no comments and strings any more.
fn statements(code: &str) -> Vec<Statement<'_>> {
    let mut found = Vec::new();
    let mut offset = 0;
    let mut skip_until = 0;
    for line in code.split_inclusive('\n') {
        let line_start = offset;
        offset += line.len();
        if line_start < skip_until {
            continue;
        }
        let start = line_start + line.len() - line.trim_start().len();
        let is_import = ["import ", "from "]
            .iter()
            .any(|word| line.trim_start().starts_with(word));
        if !is_import {
            continue;
        }
        // Goes on in the next line within brackets and after a backslash.
        let mut end = start;
        let mut is_open = false;
        let mut is_escaped = false;
        for (at, c) in code[start..].char_indices() {
            match c {
                '(' => is_open = true,
                ')' => is_open = false,
                ';' => break,
                '\n' if !is_open && !is_escaped => break,
                _ => {}
            }
            is_escaped = c == '\\' || (is_escaped && c == '\r');
            end = start + at + c.len_utf8();
        }
        let end = start + code[start..end].trim_end().len();
        skip_until = end;
        let text = &code[start..end];
        if let Some(modules) = text.strip_prefix("import ") {
            let mut at = start + "import ".len();
            let mut parts = Vec::new();
            for part in modules.split(',') {
                let indent = part.len() - part.trim_start().len();
                parts.push((at + indent, part.trim()));
                at += part.len() + 1;
            }
            found.push(Statement {
                start,
                end,
                kind: Kind::Import(parts),
            });
        } else if let Some(rest) = text.strip_prefix("from ") {
            let indent = rest.len() - rest.trim_start().len();
            let at = start + "from ".len() + indent;
            let module_end = code[at..end].find(|c: char| !is_word_char(c) && c != '.');
            let module = &code[at..module_end.map_or(end, |length| at + length)];
            let names = code[at + module.len()..end].trim_start();
            let Some(names) = names.strip_prefix("import") else {
                continue;
            };
            let names = names.split(['(', ')', ',', '\\', '\n']).map(str::trim);
            found.push(Statement {
                start,
                end,
                kind: Kind::From(at, module, names.filter(|name| !name.is_empty()).collect()),
            });
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn update(module: (&str, &str), path: &str, text: &str) -> String {
        MovedModule::new(module.0, module.1)
            .unwrap()
            .update(path, text)
            .0
    }

    #[test]
    fn absolute_imports_follow_the_module() {
        let module = ("src/pkg/price.py", "src/other/cost.py");
        let update = |text| update(module, "src/main.py", text);
        assert_eq!(
            update("from pkg.price import total # pkg.price\n"),
            "from other.cost import total # pkg.price\n"
        );
        assert_eq!(
            update("import os, pkg.price\nprint(pkg.price.total(), a.pkg.price.b, 'pkg.price.x')"),
            "import os, other.cost\nprint(other.cost.total(), a.pkg.price.b, 'pkg.price.x')"
        );
        assert_eq!(
            update("import pkg.price as p\np.total()"),
            "import other.cost as p\np.total()"
        );
        assert_eq!(
            update("import pkg.prices, price2, pkg\n"),
            "import pkg.prices, price2, pkg\n"
        );
        assert_eq!(
            update("import src.pkg.price as p"),
            "import src.other.cost as p"
        );
    }

    #[test]
    fn module_is_taken_out_of_a_list_of_names() {
        let same_name = ("pkg/price.py", "other/price.py");
        let text =
            "def f():\r\n    from pkg import (\r\n        tax,\r\n        price,\r\n    )\r\n";
        assert_eq!(
            update(same_name, "main.py", text),
            "def f():\r\n    from pkg import tax\r\n    from other import price\r\n"
        );
        let renamed = ("pkg/price.py", "pkg/cost.py");
        assert_eq!(
            update(renamed, "main.py", "from pkg import price"),
            "from pkg import cost as price"
        );
        assert_eq!(
            update(renamed, "main.py", "from pkg import price as p"),
            "from pkg import cost as p"
        );
        assert_eq!(
            update(renamed, "main.py", "from lib import price"),
            "from lib import price"
        );
        assert_eq!(
            update(
                ("pkg/price.py", "price.py"),
                "main.py",
                "from pkg import price"
            ),
            "import price"
        );
    }

    #[test]
    fn relative_imports_follow_the_module() {
        let module = ("a/b/price.py", "a/c/price.py");
        assert_eq!(
            update(module, "a/b/x.py", "from .price import t"),
            "from ..c.price import t"
        );
        assert_eq!(
            update(module, "a/c/x.py", "from ..b.price import t"),
            "from .price import t"
        );
        assert_eq!(
            update(module, "a/b/x.py", "from . import price, tax"),
            "from . import tax\nfrom ..c import price"
        );
        // What it imports itself.
        assert_eq!(
            update(
                module,
                "a/b/price.py",
                "from . import tax\nfrom ..d import e\nfrom .tax import t"
            ),
            "from ..b import tax\nfrom ..d import e\nfrom ..b.tax import t"
        );
        assert!(MovedModule::new("a/__init__.py", "b/__init__.py").is_none());
    }
}
