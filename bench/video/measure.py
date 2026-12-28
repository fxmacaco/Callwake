#!/usr/bin/env python3
"""Measures what the comparison video shows: the same questions with and without Callwake.

  pip install tiktoken
  npm install pyright@1.1.414
  python bench/video/measure.py --repos <dir with fastapi and hono> --path node_modules/.bin

Needs `callwake`, `pyright`, `pyright-langserver` and `typescript-language-server` on the PATH, the
two repositories at the commits below, and `pip install -e ".[all]"` of fastapi in `fastapi/.venv`. Uses a
daemon and a configuration of its own, so yours are neither used nor changed.
"""

import argparse
import ast
import datetime
import json
import os
import platform
import re
import shutil
import statistics
import subprocess
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import tiktoken

COMMITS = {
    "fastapi": "1144dfe85ab9b97d902588e1da50099c620b9a8a",
    "hono": "4e045df87f25992af6ec0be559f1e372ca10a382",
}
ENCODING = tiktoken.get_encoding("o200k_base")
EDITED = "fastapi/applications.py"
# Appended to the file, so that both sides have a new error to find.
MISTAKE = 'deliberate_mistake: int = "text"  # {}\n'


def tokens(text):
    return len(ENCODING.encode(text, disallowed_special=()))


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--repos", required=True, type=Path)
    parser.add_argument("--path", type=Path, help="searched for programs first")
    parser.add_argument("--runs", type=int, default=9)
    parser.add_argument("--json", type=Path, default=Path(__file__).with_name("data.json"))
    args = parser.parse_args()
    fastapi, hono = (args.repos.resolve() / name for name in COMMITS)
    venv = fastapi / ".venv"
    if not venv.is_dir():
        parser.error(f"{venv} is missing: python -m venv .venv, then install fastapi with pip install -e '.[all]'")

    with tempfile.TemporaryDirectory(prefix="callwake-", ignore_cleanup_errors=True) as home:
        bin_dir = venv / ("Scripts" if os.name == "nt" else "bin")
        env = {
            **os.environ,
            **{name: home for name in ("APPDATA", "LOCALAPPDATA", "HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_RUNTIME_DIR")},
            "USERNAME": Path(home).name,
            "USER": Path(home).name,
            "CALLWAKE_STATS_PATH": str(Path(home) / "stats.json"),
            "VIRTUAL_ENV": str(venv),
            "PATH": os.pathsep.join([str(bin_dir), *([str(args.path.resolve())] if args.path else []), os.environ["PATH"]]),
        }
        config = Path(home) / "callwake" / "config.toml"
        config.parent.mkdir()
        # Without this, the packages of fastapi are not used and the two sides find different errors.
        config.write_text(f"[presets]\npython = 'pyright'\n[security]\ntrusted_workspaces = [{json.dumps(fastapi.as_posix())}]\n", encoding="utf-8")

        def run(cwd, *command):
            program = shutil.which(command[0], path=env["PATH"])
            started = time.perf_counter()
            done = subprocess.run([program, *command[1:]], cwd=cwd, env=env, capture_output=True)
            elapsed = time.perf_counter() - started
            output = done.stdout.decode("utf-8", "replace").replace("\r\n", "\n")
            return output, elapsed

        for name, commit in COMMITS.items():
            head = run(args.repos / name, "git", "rev-parse", "HEAD")[0].strip()
            assert head == commit, f"{name} is at {head}, expected {commit}"
            assert not run(args.repos / name, "git", "status", "--short")[0], f"{name} has changes"

        try:
            data = measure(run, fastapi, hono, args.runs)
        finally:
            run(fastapi, "callwake", "stop")
    data["setup"] = {
        "date": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%d"),
        "callwake": subprocess.run(["callwake", "--version"], capture_output=True, text=True).stdout.strip(),
        "pyright": data.pop("pyright"),
        "system": platform.platform(),
        "logical_cpus": os.cpu_count(),
        "encoding": ENCODING.name,
        "commits": COMMITS,
    }
    args.json.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8", newline="\n")
    print(json.dumps(data, indent=2))


def measure(run, fastapi, hono, runs):
    edited = fastapi / EDITED
    original = edited.read_bytes()

    outline = run(fastapi, "callwake", "outline", EDITED)[0]
    definitions = (ast.ClassDef, ast.FunctionDef, ast.AsyncFunctionDef)
    names = {node.name for node in ast.walk(ast.parse(original)) if isinstance(node, definitions)}
    missing = names - set(re.findall(r"\w+", outline))
    assert not missing, f"the outline leaves out {missing}"
    grep = run(hono, "git", "grep", "-nw", "match", "--", "src")[0]
    impact = run(hono, "callwake", "impact", "src/router.ts", "match")[0]
    total, files = re.search(r"\((\d+) total across (\d+) files\)", impact).groups()
    # Otherwise the shorter answer would only be an excerpt.
    assert impact.count("\n  src/") == int(total), "impact did not list every reference"

    race = measure_race(run, fastapi, edited, original, runs)

    # Both sides see the same edit, in turns. One run each to warm up.
    sides = {"without": ("pyright", EDITED), "with": ("callwake", "check", EDITED)}
    seconds = {side: [] for side in sides}
    findings = {}
    try:
        for number in range(runs + 1):
            for side, command in sides.items():
                edited.write_bytes(original + f"\n# edit {number} {side}\n".encode())
                output, elapsed = run(fastapi, *command)
                findings[side] = count_findings(output)
                if number:
                    seconds[side].append(round(elapsed, 3))
    finally:
        edited.write_bytes(original)
    assert findings["without"] == findings["with"], f"different findings: {findings}"

    return {
        "pyright": run(fastapi, "pyright", "--version")[0].strip(),
        "race": race,
        "file": {
            "without": tokens(original.decode("utf-8").replace("\r\n", "\n")),
            "with": tokens(outline),
            "definitions": len(names),
        },
        "references": {
            "without": tokens(grep),
            "with": tokens(impact),
            "text_matches": grep.count("\n"),
            "text_match_files": len({line.split(":", 1)[0] for line in grep.splitlines()}),
            "references": int(total),
            "reference_files": int(files),
        },
        "check": {
            "without": statistics.median(seconds["without"]),
            "with": statistics.median(seconds["with"]),
            "findings": findings["with"],
            "samples": seconds,
        },
    }


def measure_race(run, fastapi, edited, original, runs):
    """Starts both at the same moment, right after an edit that contains a mistake."""
    line = original.count(b"\n") + 1
    place = f"{EDITED}:{line}:{MISTAKE.index(chr(34)) + 1}"
    sides = {"without": ("pyright", "fastapi"), "with": ("callwake", "check", EDITED)}
    seconds = {side: [] for side in sides}
    try:
        with ThreadPoolExecutor(2) as pool:
            for number in range(runs + 1):
                edited.write_bytes(original + MISTAKE.format(number).encode())
                started = {side: pool.submit(run, fastapi, *command) for side, command in sides.items()}
                outputs = {side: job.result() for side, job in started.items()}
                assert "[status: complete" in outputs["with"][0], outputs["with"][0][-300:]
                for output, _ in outputs.values():
                    assert place in output.replace("\\", "/"), f"{place} is missing: {output[-600:]}"
                if number:
                    for side, (_, elapsed) in outputs.items():
                        seconds[side].append(round(elapsed, 3))
    finally:
        edited.write_bytes(original)
    return {
        "without": statistics.median(seconds["without"]),
        "with": statistics.median(seconds["with"]),
        "error": place,
        "summary": outputs["without"][0].strip().splitlines()[-1],
        "samples": seconds,
    }


def count_findings(output):
    summary = re.search(r"(\d+) errors?, (\d+) warnings?", output)
    if summary:
        return sum(map(int, summary.groups()))
    assert "[status: complete" in output, output[-300:]
    hidden = re.search(r"\.\.\.and (\d+) more", output)
    shown = len(re.findall(r"^\s*(?:\[?(?:error|warning|info|hint)\b)", output, re.MULTILINE | re.IGNORECASE))
    return shown + (int(hidden.group(1)) if hidden else 0)


if __name__ == "__main__":
    main()
