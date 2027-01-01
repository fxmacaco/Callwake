# Testing answers

The worst mistake that Callwake can make is to call broken code clean, because an agent stops looking there. Unit tests alone do not find that, since they only know what somebody has thought of. So errors are also written into files on purpose: Callwake is asked at once, and then the compiler of the language says who was right.

There are two such tests. One goes through known kinds of errors in small projects, and the other plants errors at random in real ones.

## Small projects in eight languages

[`scripts/truth-harness.mjs`](../scripts/truth-harness.mjs) creates a small project for each language and repeats these steps with every kind of error:

1. Restore the working code and ask about it. Any error in the answer is a **false alarm**.
2. Write the error and ask at once. An answer that is `complete` and has no error is a **false clean**.
3. Compare the errors with those of the compiler. One that only the compiler has is **missed**.

The questions take turns between `check`, the hook and the MCP tool, and every worker has a daemon of its own. An answer that says by its status that it is incomplete is no mistake, but it is counted.

| Language | Kinds of errors | Compared with |
| --- | ---: | --- |
| TypeScript | 16 | `tsc` |
| Python | 18 | `pyright` |
| Rust | 19 | `cargo check` |
| Go | 15 | `go build` |
| Java | 18 | Gradle |
| Kotlin | 18 | Gradle |
| C# | 17 | `dotnet build` |
| C++ | 19 | `clang++` or `g++` |

About half of them are errors in the file itself, such as a wrong type, an unknown name, a missing `return` or a syntax error. The others are about everything around it, where a server that stays warm is most likely to be wrong:

- Another file was changed, deleted, added or renamed, and the file that uses it is asked about. Where a language has them, that file is in another module, in a library or a header.
- A whole directory is checked, or a file together with everything that depends on it.
- The configuration is broken or was changed, such as `tsconfig.json`, `Cargo.toml`, a Gradle build or `compile_flags.txt`, or a library was removed from it.

For Rust, TypeScript and Python, a second part repeats what has once led to a false clean: edits while a check is running, edits that keep the size and the time of a file, files below a directory named `build`, and failing build scripts.

### Results for 1.2.0

On Windows 11, on 2027-01-01:

| Language | Errors written | False cleans | Missed | False alarms | Median time | p95 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| TypeScript | 64 | 0 | 0 | 0 | 0.12 s | 2.1 s |
| Python | 72 | 0 | 0 | 0 | 0.35 s | 3.2 s |
| Rust | 76 | 0 | 0 | 0 | 0.60 s | 1.4 s |
| Go | 60 | 0 | 0 | 0 | 0.40 s | 9.2 s |
| Java | 72 | 0 | 0 | 0 | 0.17 s | 1.2 s |
| Kotlin | 36 | 0 | 0 | 0 | 0.48 s | 2.2 s |
| C# | 34 | 0 | 0 | 0 | 0.29 s | 4.5 s |
| C++ | 76 | 0 | 0 | 0 | 0.48 s | 1.9 s |
| All | 490 | 0 | 0 | 0 | | |

- Each run asks twice, once about the working code and once about the broken one.
- The times are those of the answers, from the start of the command to its end. The p95 comes from the cases in which a server has to be restarted or loads a project again.
- The repeated mistakes of the past in Rust, TypeScript and Python led to no false clean either.
- C# and Kotlin were compared with a build from ten hours before the release. After that, nothing was changed that only concerns them, but some code that all languages share.
- The same comparison also ran on GitHub with Ubuntu and macOS. This is where the late reports of macOS and the old headers of `clangd` were found, which the [changelog](../CHANGELOG.md) names. After the corrections, C++ had no false clean in 1,600 runs on Ubuntu and 800 on macOS.

### Run it

```bash
cargo build --release --locked
node scripts/truth-harness.mjs                                  # Rust, TypeScript and Python
node scripts/truth-harness.mjs --only go,java,cpp --runs 60     # others, if their tools are installed
node scripts/truth-harness.mjs --only rust --match macro        # only some of the cases
```

It needs Node.js, and the server and compiler of each language on the `PATH` or in a directory that `--path` names. Your own daemon is neither used nor stopped. The exit code is 0 if there was no false clean and every answer has stated its status.

## Random errors in real projects

Small projects are tidy, and real ones are not. So errors were also planted in copies of five projects that were not written for this: a plugin in Java, two programs in Rust, one of them Callwake itself, one in C++, and a collection of scripts in Python. A program picked a random line for each error, wrote it, asked Callwake, and then the compiler.

| Language | Planted | Rejected by the compiler | Reported by Callwake | Missed | False alarms | Median time |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Python | 38 | 23 | 23 | 0 | 0 | 0.2 to 0.3 s |
| Java | 30 | 28 | 28 | 0 | 0 | 0.6 s |
| Rust | 61 | 59 | 59 | 0 | 0 | 1.2 to 2.5 s |
| C++ | 18 | 15 | 15 | 0 | 0 | 0.3 s |
| All | 147 | 125 | 125 | 0 | 0 | |

The errors were a wrong name, a deleted bracket, a number that became text, a wrong import, a function that was renamed only where it is defined, a wrong return value and, for Rust, an error within a macro. The other 22 are no errors for the compiler, for example a number in a comment or a function in Python that returns something else than before. Callwake did not report these either.

What this has shown:

- **One mistake.** An error in the code of a Rust macro such as `assert_eq!` was reported, but in the file of Rust that defines the macro. It is corrected, and now one of the kinds of errors above.
- **The line can differ by one.** For two of the deleted brackets in Java, the language server names the line next to the one of the compiler.
- **Some answers take longer.** In Java, asking for everything that depends on a file after one of its methods was renamed took 10 to 20 s.
- **In Rust, an error can hide others.** The compiler stops at some errors before it looks at the rest. The answer then lists what it has found and is `partial`.

## What this does not cover

- TypeScript, Go, C# and Kotlin were only compared in small projects.
- All answers can only be as good as the language server. A server and a compiler of different versions may disagree, above all for TypeScript and Python. Where Callwake notices that, the answer is `partial`.
- 140 kinds of errors are a small part of what a compiler knows.
- `rename`, `move`, `delete`, `check --fix` and `undo` have tests of their own in `tests/` and in `src/tools/`. They check what they have changed in the same way as `check` does.

If Callwake ever calls something clean that your compiler rejects, please [open an issue](https://github.com/fxmacaco/callwake/issues/new/choose) with the code. It becomes one more case in the script.
