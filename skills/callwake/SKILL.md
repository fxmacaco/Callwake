---
name: callwake
description: Get diagnostics, references, type signatures and file outlines from a warm language server, rename symbols safely and run only the affected tests with the Callwake CLI or MCP server. Use after editing TypeScript, JavaScript, Python, Rust, Go, Java, C or C++ code to check for errors, to rename a symbol, before changing the signature of one to see what it affects, and before reading a large source file.
license: MIT
compatibility: Requires the callwake binary and an installed language server for the project's language (vtsls, tsc of TypeScript 7, typescript-language-server, basedpyright, pyright, rust-analyzer, gopls, jdtls or clangd).
metadata:
  repository: https://github.com/fxmacaco/callwake
---

# Callwake

Callwake keeps language servers running in a background daemon, so only the first call has to load the project. Only `rename` changes code.

## When to use what

| Situation | Command | MCP tool |
| --- | --- | --- |
| You edited a file | `callwake check <file>` | `check` |
| You changed what other files use | `callwake check <file> --dependents` | `check` with `dependents: true` |
| You want to rename a symbol | `callwake rename <file> <symbol> <new-name>` | `rename` |
| You want to know whether a change breaks tests | `callwake tests <files> --run` | `tests` with `run: true` |
| You are about to remove or change a symbol | `callwake impact <file> <symbol> --summary-only` | `impact` with `summary_only: true` |
| You need the type or definition of a name | `callwake context <file> <symbol>` | `context` |
| You are about to read a large file | `callwake outline <file>` | `outline` |
| Results are missing or a call fails | `callwake doctor` | none, use the CLI |
| A language server is missing | Ask the user to run `callwake setup` | none |

There is no `symbols` command. `outline` lists the symbols of a file.

Keep using text search for strings, comments, configuration files and other languages. Run the project's own build and tests before you finish: `check` does not replace them.

## Rules that prevent wrong conclusions

1. **Read the output of `check`, not only its exit code.** The command exits with 0 when it completed, even if it found errors.
2. **Only `status: complete` without errors means clean**, and only for the scope it names. `scope: file a.ts only` says nothing about the files that use `a.ts`. `--dependents` checks those too.

   | Status | What to do |
   | --- | --- |
   | `complete` | Fix the listed errors, if any |
   | `partial` | Read the reason. Repeat the call if something is still loading or running, otherwise fix the cause or run the project's own checker. |
   | `stale` | Repeat the call |
   | `unavailable` | Nothing was checked. Run `callwake doctor` or the project's own checker. |

3. **Exit code 3 means incomplete.** Do not treat the result as "no errors" or "no references". `impact`, `context` and `outline` end with this warning while the server is loading the project, and JSON contains `"indexing": true`:

   ```text
   [warning: language server still indexing — results may be incomplete; retry in a moment]
   ```

4. **Work inside the project.** Relative paths start at the working directory. Files outside the enclosing repository are rejected, and so are links that lead there and files above 16 MiB.
5. **Save first.** Callwake reads files from disk.

| Exit code | Meaning |
| --- | --- |
| 0 | Complete result, even if it is empty or lists errors |
| 1 | Error, such as an unknown symbol or a missing language server. A check is `unavailable`. |
| 2 | Invalid arguments |
| 3 | Incomplete result: a `partial` or `stale` check, or a language server that is still indexing |

## check

`callwake check [PATH] [--dependents] [--json]`

Reports up to 20 diagnostics, errors first. `PATH` is a file or a directory and defaults to the working directory.

```text
$ callwake check src/lib.rs
[error] src/lib.rs:6:5 (E0308) mismatched types expected `String`, found `u32`
[status: complete | scope: file src/lib.rs only, compiled with package shop]

$ callwake check src/lsp/encoding.rs
No diagnostics.
[status: complete | scope: file src/lsp/encoding.rs only, compiled with package callwake]
```

With `--json`, the result has the fields `diagnostics`, `total_count`, `truncated_count`, `overflow_notice`, `status`, `reason`, `scope`, `errors_elsewhere`, `first_error_elsewhere`, `indexing` and `skipped_files`. Each diagnostic has `uri`, `range`, `severity` (`error`, `warning`, `information` or `hint`), `code`, `source` and `message`. Lines and columns in `range` start at 0. Those in text output start at 1.

A directory is checked file by file. If some could not be checked, the status is `partial` and names the reason, also if errors were found. For Rust, this includes files that no crate contains or that a `cfg` leaves out, and files that were not compiled because of errors elsewhere. For Rust, every check runs `cargo check` for the package of the file, or for the workspace if `PATH` is a directory. Check a directory after changing something that other packages use. A line such as `[note: 2 errors in other files, first [error] ...]` points to errors outside the scope.

For automatic checks after an edit, `callwake hook --file <FILE>` prints its status and the errors of the file:

```text
$ callwake hook --file src/lib.rs
[callwake] complete: 1 error in src/lib.rs (only this file, compiled with package shop)
  L6:5 mismatched types expected `String`, found `u32`
```

`--file` never stays silent. Without a line that starts with `[callwake] complete: no errors`, the file is not known to be clean. The exit codes are those of `check`. After 40 seconds without an answer, it says that there is no verdict and exits with 3. `--max-wait <SECONDS>` changes the time.

In Claude Code, `callwake install --client claude --with-hook` sets up `callwake hook --claude`, which does this after every edit and adds the result to the conversation. If such a line follows an edit, there is no need to check the file again unless it says `partial`, `stale` or `unavailable`. Files in other languages get no line.

The same setup keeps you from finishing while files that you changed, or that depend on them, have errors. The message starts with `[callwake] Not finished yet`. Fix the errors that it lists, or tell the user why you leave them.

## rename

`callwake rename <FILE> <SYMBOL> <NEW_NAME> [--line <LINE>] [--dry-run] [--json]`

Renames a symbol wherever it is used, checks these files and all that depend on them, and restores everything if there are errors that were not there before. Prefer it over editing the places yourself.

```text
$ callwake rename src/price.ts price cost
Renamed price -> cost: 3 places in 2 files.
  src/cart.ts (2)
  src/price.ts (1)
Still in comments or strings: src/cart.ts:1, src/price.ts:1
[status: complete | no new errors in 3 files: the changed ones and all that depend on them]
```

- `[status: undone]` means that nothing changed, and the lines above it say which errors there would have been. Exit code 1.
- `partial` means that the symbol was renamed, but that not everything could be checked. Exit code 3.
- Comments, strings and other kinds of files keep the old name. Look at the listed places yourself.
- A Java class takes its file along.

## tests

`callwake tests <FILES>... [--run] [--json]`

Names the test files that depend on the given source files, and the command that runs only those. With `--run`, it runs them and prints the failures. That needs a project in `trusted_workspaces`, which is the decision of the user. Exit code 1 means that a test failed, and 3 that some were not run. For Java, C and C++, it only names the files.

## impact

`callwake impact <FILE> <SYMBOL> [OPTIONS]`

Finds all references to a symbol. `FILE` is any file that contains it, preferably the one that declares it. Start with the summary:

```text
$ callwake impact src/lsp/fuzzy.rs resolve_symbol --summary-only
References for 'resolve_symbol' (5 total across 2 files):
src/lsp/fuzzy.rs (3), src/daemon/server/handlers.rs (2)
```

Then list the call sites you need:

```text
$ callwake impact src/lsp/fuzzy.rs resolve_symbol --limit 3
References for 'resolve_symbol' (5 total across 2 files):
src/lsp/fuzzy.rs (3), src/daemon/server/handlers.rs (2)
  src/daemon/server/handlers.rs:21:39  use crate::lsp::fuzzy::{is_mentioned, resolve_symbol, ResolvedSymbol};
  src/daemon/server/handlers.rs:296:9  resolve_symbol(
  src/lsp/fuzzy.rs:60:8  pub fn resolve_symbol(
...and 2 more (next: offset 3)
```

| CLI option | MCP argument | Meaning |
| --- | --- | --- |
| `--summary-only` | `summary_only` | Only the number of references per file |
| `--path-filter <PATTERN>` | `path_filter` | Keep only matching files (glob, path prefix or part of a path) |
| `--exclude <PATTERN>` | `exclude` | Leave out matching files |
| `--limit <LIMIT>` | `limit` | Reference lines to print, 30 by default and at most 500 |
| `--offset <OFFSET>` | `offset` | Reference lines to skip |
| `--line <LINE>` | `line_hint` | Line of the symbol, starting at 1, if its name occurs more than once |
| `--json` | none | Structured output |

- The count includes the declaration and imports.
- Only direct references are listed. For the callers of a caller, run `impact` again on that symbol.
- A `Note:` at the end names reasons why references may be missing, such as other `tsconfig.*.json` projects.

## context

`callwake context <FILE> <SYMBOL> [--line <LINE>] [--json]`

Prints the resolved signature, the documentation and the first lines of the definition. For a definition outside of the repository, such as one in an installed library, it only prints the location.

## outline

`callwake outline <FILE> [--json]`

Lists up to 200 symbols with their line ranges. Read only the ranges you need afterwards.

```text
$ callwake outline src/lsp/encoding.rs
src/lsp/encoding.rs:
  struct Position (L3-L8)
    field line (L6)
    field character (L7)
  ...
  fn utf8_byte_col_to_utf16 (L17-L31)
  fn split_lines_crlf_safe (L33-L40)
```

## doctor

`callwake doctor [--json]`

Shows which language servers were found and where, which program runs for each language in the current directory, the state of the daemon and the log directory. Shortened, with a generic home directory:

```text
$ callwake doctor
callwake doctor v1.0.0 (protocol v1)
This binary:    /home/me/.cargo/bin/callwake
On PATH:        this binary
...
Daemon status:  stopped

Language Servers:
  [MISSING] pyright                      (python               ) -> pyright-langserver not found; install: npm install -g pyright
  [OK]      rust-analyzer                (rust                 ) -> /home/me/.cargo/bin/rust-analyzer [PATH]

Runs for files in /home/me/shop:
  rust       rust-analyzer -> /home/me/.cargo/bin/rust-analyzer [PATH]
  rust       cargo -> /home/me/.cargo/bin/cargo [PATH], for check
```

- `On PATH:` and `Daemon status:` name another `callwake` binary if that is what clients or the daemon use. `callwake stop` ends an outdated daemon.
- `Runs for files in <directory>:` also shows mistakes in the `callwake.toml` of the project.
- `Daemon status:  stopped` is normal. The next call starts the daemon.
- `[MISSING]` only matters for the languages of the project, and one server per language is enough. Ask before you install one, for example with `callwake setup --no-clients --yes`.
- Java needs the project in `trusted_workspaces`, because `jdtls` runs its Gradle or Maven build.
- `not run: <path>` names a server that comes with the project. It, the project's own TypeScript version and its Python environment are only used if the user lists the project in `trusted_workspaces` of the global configuration. A `partial` check can have the same cause. This is the decision of the user: ask, and do not edit that file yourself.
- `callwake status` shows the running daemon, its language servers and their memory use, and `callwake stop` stops it. The next call starts a fresh one.

## MCP server

`callwake mcp` speaks MCP over stdio. Add it to the client's configuration:

```json
{
  "mcpServers": {
    "callwake": {
      "command": "callwake",
      "args": ["mcp"]
    }
  }
}
```

`callwake install --print-config json` prints this snippet, and `--print-config toml` the TOML version. The client has to start the server inside the project, because that directory decides which files it may read.

| Tool | Required | Optional |
| --- | --- | --- |
| `check` | | `path`, `dependents` |
| `impact` | `file`, `symbol` | `line_hint`, `summary_only`, `path_filter`, `exclude`, `limit`, `offset` |
| `rename` | `file`, `symbol`, `new_name` | `line_hint`, `dry_run` |
| `tests` | `files` | `run` |
| `context` | `file`, `symbol` | `line_hint` |
| `outline` | `file` | |

Results are the same text as on the command line. MCP has no exit codes, so read the status line of `check` and look for the indexing warning of the other tools. Failed calls have `isError: true` and a text that contains `error:`. Arguments of the wrong type are rejected with the JSON-RPC error `-32602`. Calls can run at the same time, and their results arrive in the order in which they finish.
