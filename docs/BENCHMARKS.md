# Benchmarks

These measurements are from before the project was called Callwake. Commands, paths and symbols are written with the names of today, and the commits of this repository that they name are not part of its history.

Measurements of Callwake 0.7.0 on four repositories, taken with [`scripts/bench-v070.mjs`](https://github.com/fxmacaco/callwake/blob/main/scripts/bench-v070.mjs). The tables are rounded from the raw samples in [`bench/v070-windows.json`](https://github.com/fxmacaco/callwake/blob/main/bench/v070-windows.json). Results of older versions are [listed separately](#older-results). How often the answers are right is a question of its own, which [docs/TESTING.md](TESTING.md) answers.

In short: after an edit, Callwake answers faster than `pyright` and `tsc`, and slower than an incremental `cargo check`. Repeated questions about unchanged files take a few milliseconds over MCP.

The Rust numbers for `check` no longer apply since 0.8.0, which runs `cargo check --all-targets` for the package of the file instead of asking `rust-analyzer`. On the same machine, with a constant appended to the file before every run and all three commands in turns:

| Package, edited file | Runs | `cargo check` | `cargo check --all-targets` | `callwake check` |
| --- | ---: | ---: | ---: | ---: |
| Callwake, `src/error.rs` | 7 | 2.43 s | 3.64 s | 3.83 s |
| grep-searcher of ripgrep, `src/lib.rs` | 21 | 0.52 s | 0.72 s | 0.89 s |
| Callwake, unchanged | 7 | 0.30 s | 0.33 s | 0.49 s |
| grep-searcher, unchanged | 7 | 0.18 s | 0.20 s | 0.35 s |

These are medians, and include starting the process. With the same flags, Callwake adds between 0.16 and 0.2 s to Cargo. A plain `cargo check` takes less because it leaves out tests, examples and benchmarks. The second column was run with `--keep-going --message-format=json`, as Callwake does.

## The comparison in the README

The animation and the table in the README show the current version on 2026-12-28, on Windows 11 with 12 logical CPUs. [`bench/video/data.json`](../bench/video/data.json) has all samples. Both repositories are at the commits listed below, and tokens are counted with the `o200k_base` encoding.

| Repository | Without Callwake | With Callwake | |
| --- | ---: | ---: | ---: |
| fastapi | `pyright fastapi`: 3.77 s | `callwake check fastapi/applications.py`: 0.56 s | 6.7× faster |
| fastapi | `cat fastapi/applications.py`: 37,399 tokens | `callwake outline fastapi/applications.py`: 2,042 tokens | 18.3× fewer |
| hono | `git grep -nw match -- src`: 11,115 tokens | `callwake impact src/router.ts match`: 573 tokens | 19.4× fewer |
| Both token rows | 48,514 tokens | 2,615 tokens | 18.6× fewer |
| fastapi, the same file on both sides | `pyright fastapi/applications.py`: 1.42 s | `callwake check fastapi/applications.py`: 0.54 s | 2.6× faster |

- `outline` lists every class and function with its lines, but not their code, and leaves out the innermost variables of this file. To change a function, an agent still has to read that part.
- `git grep` finds 432 lines with the word in 63 files. `impact` lists all 16 references to this one method, in 12 files. The gain is smaller for names that are rare.
- The first row is the race that opens the animation. Both commands start at the same moment, right after an edit with a mistake, with the daemon already running and the project loaded. Both report the mistake at `applications.py:5131:27`. They do not do the same work: `pyright` also checks all other files of the package and prints `43 errors, 1 warning, 0 informations`, while Callwake only answers for the edited file. The last row compares the same file on both sides.
- The times are medians of 9 runs with pyright 1.1.414, which starts anew each time.
- These are single questions and not the cost of a whole task, which also contains the prompt, the edits and the replies.

```bash
pip install tiktoken playwright imageio-ffmpeg
npm install pyright@1.1.414
python bench/video/measure.py --repos /path/to/repos --path node_modules/.bin   # writes data.json
python bench/video/render.py                                                    # draws the animation from it
```

## Whole tasks with and without Callwake

The numbers above are for single questions. This is what Claude Code used for three whole tasks, each given to one agent that had Callwake and one that did not, on 2026-12-31. The project is Callwake 1.1.0 itself, with about 50,800 lines of Rust.

| Task | Without Callwake | With Callwake | |
| --- | ---: | ---: | ---: |
| Rename the method `ProgressTracker::state`, one of many things with this name | 27,448 and 17,869 tokens | 12,847 and 10,129 tokens | 49% fewer |
| List all functions that call `confine_path_in_workspace`, and the callers of those | 21,207 and 18,689 tokens | 12,809 and 13,257 tokens | 35% fewer |
| Explain how `rename` works, from the command line to the files | 40,240 tokens | 36,955 tokens | 8% fewer |

All ten results were right: the renamed copies are identical and compile, the lists match a separate search of the source, and all line numbers in the explanations are correct. So Callwake saved reading here, but did not make the answers better.

- **The more a task is about reading code, the less Callwake helps.** To explain how something works, both agents read the same functions.
- Two runs per cell, or one for the last task, are few. The two runs without Callwake of the first task differ by a third, so take the percentages, which compare the averages, as a rough size.
- Between the first and the second run with Callwake, `callers` and `rename` were changed to list all lines, because the agents had searched for them again. The last task was not repeated.
- Tokens are what the conversation grew by, from the first request to the end of the last reply. The roughly 48,000 tokens that each agent starts with are the same on both sides and are left out. As every request sends the whole conversation again, fewer steps also save: the agents with Callwake made 3 to 4 requests for the first two tasks, and the others 4 to 5.
- The agents were subagents of Claude Code with Claude Sonnet 5.6. They ran `callwake` as a command that the task described in 154 tokens, with the project already loaded. The MCP server, which takes about 528 tokens for its tools, and the hooks were not part of this.
- Times are left out, because the agents ran at the same time.

## Setup

| | |
| --- | --- |
| Date | 2026-12-25 02:21 UTC |
| CPU | Intel Core i7-3770, 3.40 GHz, 4 cores, 8 threads |
| RAM | 15.89 GiB |
| OS | Windows 11 Pro Insider Preview, build 26340, x64 |
| Callwake | 0.7.0, `cargo build --release --locked`, 1,850,368 bytes |
| Callwake source | Commit `9300462` plus changes that were not committed yet and are part of the 0.7.0 release |
| Rust | rustc and rust-analyzer 1.100.1 |
| Python | pyright 1.1.414, from the `.venv` of the project |
| TypeScript | typescript-language-server 6.1.0, TypeScript 6.0.3 |
| Go | Measured later with 1.2.0, [see below](#go) |
| Runner | Node.js 26.15.1 |

| Repository | Commit | Checked and edited | `outline` | `impact` |
| --- | --- | --- | --- | --- |
| This repository | `9300462`, modified | `src/error.rs` | `src/cli.rs` | `src/error.rs CallwakeError` |
| `BurntSushi/ripgrep` | `496a9db` | `crates/searcher/src/lib.rs` | `crates/searcher/src/searcher/mod.rs` | `crates/searcher/src/searcher/mod.rs Searcher` |
| `fastapi/fastapi` | `1144dfe` | `fastapi/applications.py` | `fastapi/applications.py` | `fastapi/routing.py APIRouter` |
| `honojs/hono` | `4e045df` | `src/context.ts` | `src/context.ts` | `src/router.ts match` |

Times are median / p95 (nearest rank). Except in the MCP table they include starting the `callwake` process, which alone took 35.9 ms / 37.0 ms (`callwake --version`, 31 runs).

## Check after an edit

A comment is appended to the file before every run. Callwake checks the edited file through a warm daemon, 11 runs after 1 warmup run. The baseline checks the whole project or package, 3 runs after 1 warmup run.

| Repository | Baseline | Baseline time | `callwake check` | Callwake is |
| --- | --- | ---: | ---: | ---: |
| Callwake (Rust) | `cargo check --quiet` | 1.61 s (max 1.64 s) | 2.38 s / 2.49 s | 1.5× slower |
| ripgrep (Rust) | `cargo check --quiet` | 1.35 s (max 1.40 s) | 2.41 s / 2.44 s | 1.8× slower |
| fastapi (Python) | `pyright fastapi` | 8.88 s (max 8.94 s) | 1.69 s / 1.92 s | 5.3× faster |
| hono (TypeScript) | `tsc --noEmit -p tsconfig.build.json` | 1.60 s (max 1.61 s) | 140.6 ms / 169.5 ms | 11.4× faster |

- The two sides do not do the same work: the baseline also finds errors in other files.
- For Rust, `cargo check` wins. It reuses its build cache, and in these projects it was done before Callwake had an answer from `rust-analyzer`.
- `pyright` runs with the virtual environment activated. It exits with code 1 because it reports errors in this checkout.
- The root `tsconfig.json` of hono contains no files, so a plain `tsc --noEmit` checks nothing. The baseline uses `tsconfig.build.json`, which leaves out the tests.

## Command line, unchanged files

31 runs after 3 warmup runs. The cold column is a single run: the first `check` with no daemon running, until the server has loaded the project.

| Repository | First check, cold | `check` | `outline` | `impact` |
| --- | ---: | ---: | ---: | ---: |
| Callwake (Rust) | 12.58 s | 43.3 ms / 45.9 ms | 47.0 ms / 48.6 ms | 62.5 ms / 64.0 ms |
| ripgrep (Rust) | 13.38 s | 41.7 ms / 44.1 ms | 47.8 ms / 49.7 ms | 70.0 ms / 72.2 ms |
| fastapi (Python) | 3.52 s | 41.1 ms / 45.1 ms | 52.6 ms / 53.4 ms | 249.6 ms / 280.3 ms |
| hono (TypeScript) | 2.91 s | 45.5 ms / 48.7 ms | 45.8 ms / 47.7 ms | 81.5 ms / 88.8 ms |

`callwake daemon --status` took 37.3 ms / 39.7 ms, about as long as starting the process.

## MCP, unchanged files

The same requests as tool calls in one running `callwake mcp` process. 31 runs after 3 warmup runs.

| Repository | `check` | `outline` | `impact` |
| --- | ---: | ---: | ---: |
| Callwake (Rust) | 6.2 ms / 6.6 ms | 9.8 ms / 11.6 ms | 24.7 ms / 25.2 ms |
| ripgrep (Rust) | 4.2 ms / 4.5 ms | 10.6 ms / 11.8 ms | 32.5 ms / 36.8 ms |
| fastapi (Python) | 3.6 ms / 4.1 ms | 14.9 ms / 23.6 ms | 206.1 ms / 295.6 ms |
| hono (TypeScript) | 6.7 ms / 8.0 ms | 8.0 ms / 8.7 ms | 38.7 ms / 40.7 ms |

## Output size

Characters an agent has to read. `outline` is compared with the whole file, `impact` with `git grep -nw <symbol>` in the whole repository. `impact` prints at most 30 references by default, and `--summary-only` prints only the count per file.

| Repository | File | `outline` | `git grep` | `impact` | `impact --summary-only` |
| --- | ---: | ---: | ---: | ---: | ---: |
| Callwake (Rust) | 25,482 | 3,295 (-87.1%) | 15,252 | 3,393 (-77.8%) | 566 (-96.3%) |
| ripgrep (Rust) | 43,685 | 3,671 (-91.6%) | 9,062 | 2,804 (-69.1%) | 523 (-94.2%) |
| fastapi (Python) | 199,080 | 6,744 (-96.6%) | 116,566 | 4,821 (-95.9%) | 2,325 (-98.0%) |
| hono (TypeScript) | 24,713 | 3,918 (-84.1%) | 46,083 | 2,089 (-95.5%) | 687 (-98.5%) |

## Reproduce

Check out the commits above below one directory, install the dependencies of fastapi and hono, and put the language servers on your `PATH`. The runner needs Node.js and no packages, downloads nothing, and skips what is missing or at another commit.

```bash
cargo build --release --locked
node scripts/bench-v070.mjs --repos /path/to/repos --json target/bench-v070.json
node scripts/bench-v070.mjs --only self --runs 31      # this repository only
```

It stops the running daemon before each repository, keeps its calls out of your statistics, and restores each file it edits. `--no-edit` leaves files alone.

## Go

`go` and `gopls` were not installed when the tables above were measured. [`scripts/verify-gopls.mjs`](https://github.com/fxmacaco/callwake/blob/main/scripts/verify-gopls.mjs) creates a small Go module with three packages, checks the answers of `doctor`, `check`, `impact` and `outline`, and times them. With Callwake 1.2.0, Go 1.27.5 and `gopls` 0.25.0 on Windows 11, on 2027-01-01, all answers were right:

| Command | Runs | Median | p95 |
| --- | ---: | ---: | ---: |
| First `callwake check`, cold | 1 | 3.32 s | |
| `callwake check`, file unchanged | 31 | 63.7 ms | 78.4 ms |
| `callwake check` after an edit | 1 | 80.4 ms | |
| `callwake impact` | 31 | 78.6 ms | 122.6 ms |
| `callwake outline` | 31 | 41.8 ms | 43.4 ms |
| `go vet` on the whole module | 3 | 1.24 s | 1.25 s |

The times include starting the process. `go vet` looks at all packages, and `check` only at one file. The module is tiny, so this says little about large projects. To repeat it:

```bash
go install golang.org/x/tools/gopls@latest
node scripts/verify-gopls.mjs
```

Without `go` or `gopls` it measures nothing and exits with code 2.

## Older results

These numbers were not measured again in this run and should not be mixed with the tables above. [`bench/RESULTS.md`](https://github.com/fxmacaco/callwake/blob/main/bench/RESULTS.md) has their details.

| Measurement | Version | Baseline | Callwake |
| --- | --- | ---: | ---: |
| Check after an edit, `fastapi/fastapi`, one recorded run on Windows 11 | 0.6.0 | 10.27 s | 1.37 s |
| Repeat check, `colinhacks/zod`, Linux | 0.1.0 | 11.67 s | 84.1 ms |
| `callwake daemon --status`, Windows 11 | 0.7.0, earlier build | | 18.7 ms |

Process start dominates the status figure, and Node.js starts processes more slowly than other launchers. Started from Python on the same day, this build took 16.6 ms / 17.1 ms (31 runs), and `callwake --version` 15.4 ms / 16.2 ms. These two are not in the JSON file.
