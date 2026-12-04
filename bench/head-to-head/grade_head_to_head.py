import argparse
import collections
import hashlib
import json
import pathlib
import subprocess
import sys
import tempfile

HERE = pathlib.Path(__file__).resolve().parent
ROOT = HERE.parents[1]


def pinned_files():
    verified = set()
    for line in (HERE / "SHA256SUMS").read_text().splitlines():
        expected, name = line.split("  ", 1)
        path = ROOT / name
        actual = hashlib.sha256(path.read_bytes()).hexdigest()
        if actual != expected:
            raise ValueError(f"checksum mismatch for {name}")
        verified.add(path)
    return verified


def run(command, data=b""):
    return subprocess.run(command, cwd=ROOT, input=data, capture_output=True, timeout=90)


def expected(path, default=b""):
    return path.read_bytes() if path.is_file() else default


def grade_golden(mo, name, candidate):
    folder = ROOT / "tests/golden" / name
    entry = expected(folder / "entry").decode().strip()
    program = entry or (folder / "main.mo").relative_to(ROOT)
    command = expected(folder / "command", b"run").decode().strip()
    arguments = expected(folder / "args").decode().splitlines()
    argv = [*candidate, *arguments] if candidate else [mo, command, program, *arguments]
    result = run(argv, expected(folder / "stdin"))
    want = (int(expected(folder / "status", b"0")), expected(folder / "stdout"),
            expected(folder / "stderr"))
    if (result.returncode, result.stdout, result.stderr) != want:
        raise ValueError(f"expected {want!r}; got {result.returncode, result.stdout, result.stderr!r}")


def grade_mcp(mo, candidate):
    requests = [
        {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}},
        {"jsonrpc": "2.0", "method": "notifications/initialized"},
        {"jsonrpc": "2.0", "id": 2, "method": "tools/list"},
    ]
    result = run(candidate or [mo, "mcp"], "".join(json.dumps(row) + "\n" for row in requests).encode())
    records = {item["id"]: item for item in map(json.loads, result.stdout.splitlines())}
    functions = {tool["name"] for tool in records[2]["result"]["tools"]}
    if result.returncode or records[1]["result"]["serverInfo"]["name"] != "mo" or "mo_doc" not in functions:
        raise ValueError("expected a successful MCP handshake and the mo_doc tool")


def grade_diff(mo, candidate):
    old = HERE / "reference/old.mo"
    new = HERE / "reference/broken.mo"
    with tempfile.TemporaryDirectory(prefix="mo-head-to-head-") as directory:
        folder = pathlib.Path(directory)
        (folder / "old").mkdir()
        (folder / "new").mkdir()
        left = folder / "old/main.mo"
        right = folder / "new/main.mo"
        left.write_bytes(old.read_bytes())
        right.write_bytes(new.read_bytes())
        result = run([*(candidate or [mo, "diff", "--json"]), left, right])
    records = [json.loads(line) for line in result.stdout.splitlines()]
    report = next(row for row in records if row["record"] == "diff")
    if result.returncode != 1 or report["contracts"]["failed"] < 1:
        raise ValueError("expected the old contract to reject the revised implementation")


def main():
    parser = argparse.ArgumentParser(description="Grade the frozen Phase 4 benchmark tasks.")
    parser.add_argument("--mo", type=pathlib.Path, default=ROOT / "target/release/mo")
    parser.add_argument("--submissions", type=pathlib.Path, help="JSON object mapping task IDs to argv lists")
    parser.add_argument("tasks", nargs="*")
    args = parser.parse_args()
    verified = pinned_files()
    tasks = {path.stem: json.loads(path.read_text()) for path in sorted((HERE / "tasks").glob("*.json"))}
    if collections.Counter(row["area"] for row in tasks.values()) != {"cli": 10, "data": 10, "services": 10}:
        raise ValueError("expected ten pinned tasks in each of three areas")
    if any(HERE / "tasks" / f"{key}.json" not in verified for key in tasks):
        raise ValueError("unverified task descriptor")
    if unknown := set(args.tasks) - tasks.keys():
        parser.error(f"unknown tasks: {', '.join(sorted(unknown))}")
    submissions = json.loads(args.submissions.read_text()) if args.submissions else {}
    mo = args.mo.resolve()
    failed = 0
    for identifier in args.tasks or tasks:
        task = tasks[identifier]
        try:
            candidate = submissions.get(identifier)
            if args.submissions and not candidate and "v0" not in task:
                raise ValueError("missing submission command")
            if "golden" in task:
                grade_golden(mo, task["golden"], candidate)
            elif task.get("driver") == "mcp-discovery":
                grade_mcp(mo, candidate)
            elif task.get("driver") == "diff-contract":
                grade_diff(mo, candidate)
            else:
                result = run([sys.executable, ROOT / "bench/v0/grade.py", "--check",
                              "--mo", mo, task["v0"]])
                if result.returncode:
                    raise ValueError(result.stdout.decode() + result.stderr.decode())
            print(f"PASS {identifier}")
        except (ValueError, KeyError, StopIteration, OSError, subprocess.TimeoutExpired) as error:
            print(f"FAIL {identifier} {error}")
            failed += 1
    total = len(args.tasks or tasks)
    print(f"{total - failed}/{total} tasks passed")
    raise SystemExit(bool(failed))


if __name__ == "__main__":
    main()
