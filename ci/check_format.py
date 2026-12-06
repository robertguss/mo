#!/usr/bin/env python3
"""Check the real formatter on every tracked .mo file, without rewriting the corpus.

Run from any directory: python3 ci/check_format.py MO...
Invalid syntax must be refused without a rewrite. Accepted files must reach a
fixed point after one pass, preserve checker diagnostics apart from locations,
and preserve execution results. Runs use empty stdin and arguments in separate
capability roots seeded with golden data. Golden cases also use recorded inputs.
"""

import argparse
import concurrent.futures
import json
import os
import pathlib
import re
import shutil
import subprocess
import tempfile
from collections import Counter

ROOT = pathlib.Path(__file__).resolve().parent.parent
POSITIONS = {"start", "end", "line", "column", "end_line", "end_column"}


def diagnostic(value):
    if isinstance(value, dict):
        return {k: diagnostic(v) for k, v in value.items() if k not in POSITIONS}
    if isinstance(value, list):
        return [diagnostic(v) for v in value]
    return value


def invoke(binary, folder, *args, stdin=b""):
    result = subprocess.run([str(binary), *map(str, args)], cwd=folder,
                            input=stdin, capture_output=True, timeout=120)
    assert result.returncode >= 0, f"{args}: signal {-result.returncode}"
    return result


def default_command(folder, path):
    text = (folder / path).read_text(encoding="utf-8", errors="ignore")
    if re.search(r"\bfn\s+main\s*\([^)]*:\s*HttpServer\b", text):
        return "test"
    return "run"


def check(binary, folder, path):
    result = invoke(binary, folder, "check", "--json", path)
    records = [diagnostic(json.loads(line)) for line in result.stdout.splitlines()]
    assert records and records[-1]["record"] == "totals", (path, result)
    assert not result.stderr, (path, result.stderr)
    return result.returncode, records


def test_output(output, folder):
    return re.sub(rb"(?m)^((?:passed|failed|stopped|  at) [^\n]+  |"
                  rb"  in the start value  |  in the interval of timer [^\n ]+  )(?:" +
                  re.escape(bytes(folder) + b"/") + rb")?([^\n]+\.mo):\d+:\d+$",
                  rb"\1\2:<position>", output)


def execute(binary, folder, path, command="run", arguments=(), stdin=b""):
    with tempfile.TemporaryDirectory(prefix="mo-format-run-") as work:
        for data in (folder / "tests/golden").glob("*/data"):
            shutil.copytree(data, pathlib.Path(work) / data.relative_to(folder), symlinks=True)
        result = invoke(binary, work, command, folder / path, *arguments, stdin=stdin)
        written = {str(p.relative_to(work)): p.read_bytes()
                   for p in pathlib.Path(work).rglob("*") if p.is_file()}
    if command == "run" and result.stderr.startswith(b"error E0079:"):
        assert result.returncode == 1 and not result.stdout
        return None
    # Bug stack frames carry byte offsets, not program output.
    errors = re.sub(rb"(?m)^(  at [^\n]*\.mo:)\d+\.\.\d+(\))$",
                    rb"\1<span>\2", result.stderr)
    errors = re.sub(rb"(?m)^(thread '[^']*' )\([0-9]+\)( panicked at )",
                    rb"\1(<tid>)\2", errors)
    output = test_output(result.stdout, folder) if command == "test" else result.stdout
    return result.returncode, output, errors, written


def audit(binary, tracked, fixture_corpus=False):
    programs = [p for p in tracked if p.suffix == ".mo" and (not fixture_corpus or
                p.parts[:2] in {("tests", "golden"), ("grammar", "tests")} or
                p.parts[0] == "examples")]
    counts = Counter()
    failures = []
    with tempfile.TemporaryDirectory(prefix="mo-format-corpus-") as work:
        folder = pathlib.Path(work)
        for path in tracked:
            destination = folder / path
            destination.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(ROOT / path, destination, follow_symlinks=False)
        workers = min(8, os.cpu_count() or 4)
        with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as pool:
            def check_before(path):
                verdict = check(binary, folder, path)
                cmd = default_command(folder, path)
                run_result = execute(binary, folder, path, cmd) if verdict[0] == 0 else None
                return path, verdict, run_result

            before = {}
            runs = {}
            for path, verdict, run_result in pool.map(check_before, programs):
                before[path] = verdict
                if verdict[0] == 0:
                    runs[path] = run_result

            golden_cases = [case for case in sorted((folder / "tests/golden").iterdir()) if case.is_dir()]

            def run_golden_baseline(case):
                def read(name, default=b""):
                    file = case / name
                    return file.read_bytes() if file.exists() else default
                path = pathlib.Path(read("entry").decode().strip()) if (case / "entry").exists() \
                    else case.relative_to(folder) / "main.mo"
                command = read("command", b"run").decode().strip()
                arguments = read("args").decode().splitlines()
                stdin = read("stdin")
                expected = execute(binary, folder, path, command, arguments, stdin)
                stdout = test_output(read("stdout"), folder) if command == "test" else read("stdout")
                assert expected is not None and expected[:2] == \
                    (int(read("status", b"0")), stdout), \
                    f"golden {case.name}: baseline did not match recorded status/stdout: {expected!r}"
                return (case.name, path, command, arguments, stdin, expected)

            golden = list(pool.map(run_golden_baseline, golden_cases))

            def format_one(path):
                local_failures = []
                source = (folder / path).read_bytes()
                first = invoke(binary, folder, "format", path)
                once = (folder / path).read_bytes()
                second = invoke(binary, folder, "format", path)
                if (first.returncode, first.stdout, first.stderr) != \
                        (second.returncode, second.stdout, second.stderr) or \
                        once != (folder / path).read_bytes():
                    local_failures.append(f"{path}: format is not idempotent")
                if first.returncode:
                    kind = "refused"
                    if once != source:
                        local_failures.append(f"{path}: refused format changed the file")
                    if before[path][0] == 0:
                        local_failures.append(f"{path}: format refused a checked program\n{first.stderr!r}")
                else:
                    kind = "formatted"
                return kind, local_failures

            for kind, local_failures in pool.map(format_one, programs):
                counts[kind] += 1
                failures.extend(local_failures)

            def check_after(path):
                local_failures = []
                after = check(binary, folder, path)
                if before[path] != after:
                    local_failures.append(f"{path}: check changed\n{before[path]!r}\n{after!r}")
                run_kind = None
                if path in runs:
                    result = execute(binary, folder, path, default_command(folder, path))
                    run_kind = "no main" if runs[path] is None else "runs"
                    if runs[path] != result:
                        local_failures.append(f"{path}: run changed\n{runs[path]!r}\n{result!r}")
                return run_kind, local_failures

            for run_kind, local_failures in pool.map(check_after, programs):
                if run_kind is not None:
                    counts[run_kind] += 1
                failures.extend(local_failures)

            def verify_golden(item):
                name, path, command, arguments, stdin, expected = item
                result = execute(binary, folder, path, command, arguments, stdin)
                if expected != result:
                    return f"golden {name}: {command} changed\n{expected!r}\n{result!r}"
                return None

            for failure in pool.map(verify_golden, golden):
                if failure is not None:
                    failures.append(failure)

        assert not failures, "\n\n".join(failures)
    print(f"{binary}: {len(programs)} tracked .mo files, {counts['formatted']} formatted, "
          f"{counts['refused']} unchanged refusals, {counts['runs']} run comparisons, "
          f"{counts['no main']} modules without main, "
          f"{len(golden)} golden input comparisons")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("executables", nargs="+")
    parser.add_argument("--fixture-corpus", action="store_true",
                        help="Format the golden, grammar, and example fixtures")
    args = parser.parse_args()
    deleted = set(subprocess.check_output(
        ["git", "ls-files", "-z", "--deleted"], cwd=ROOT).split(b"\0"))
    tracked = [pathlib.Path(p.decode()) for p in subprocess.check_output(
        ["git", "ls-files", "-z"], cwd=ROOT).split(b"\0") if p and p not in deleted]
    for binary in args.executables:
        audit(pathlib.Path(binary).resolve(), tracked, args.fixture_corpus)


if __name__ == "__main__":
    main()
