#!/usr/bin/env python3
"""Compare Mo performance workloads against Python 3 and optimized Rust (`rustc -O`) baselines."""

import argparse
import json
import pathlib
import statistics
import subprocess
import sys
import tempfile
import time

ROOT = pathlib.Path(__file__).resolve().parents[2]
HERE = pathlib.Path(__file__).resolve().parent

WORKLOADS = {
    "list-building": {
        "expected": b"100000 4999950000\n",
        "mo": HERE / "list-building.mo",
        "python": """\
values = []
for i in range(100_000):
    values.append(i)
print(f"{len(values)} {sum(values)}")
""",
        "rust": """\
fn main() {
    let mut values: Vec<i64> = Vec::new();
    for i in 0..100_000_i64 {
        values.push(i);
    }
    let total: i64 = values.iter().sum();
    println!("{} {}", values.len(), total);
}
""",
    },
    "map-updates": {
        "expected": b"1000 100000 100\n",
        "mo": HERE / "map-updates.mo",
        "python": """\
counts = {}
for i in range(100_000):
    k = i % 1_000
    counts[k] = counts.get(k, 0) + 1
print(f"{len(counts)} {sum(counts.values())} {counts.get(999, 0)}")
""",
        "rust": """\
use std::collections::HashMap;

fn main() {
    let mut counts: HashMap<i64, i64> = HashMap::new();
    for i in 0..100_000_i64 {
        let entry = counts.entry(i % 1_000).or_insert(0);
        *entry += 1;
    }
    let total: i64 = counts.values().sum();
    println!("{} {} {}", counts.len(), total, counts.get(&999).copied().unwrap_or(0));
}
""",
    },
    "text-processing": {
        "expected": b"30000 130000\n",
        "mo": HERE / "text-processing.mo",
        "python": """\
text = "  Alpha,beta,λ  \\n".encode("utf-8") * 10_000
words = 0
byte_total = 0
for line in text.splitlines():
    cleaned = line.strip().lower().replace(b",", b" ")
    words += len(cleaned.split())
    byte_total += len(cleaned)
print(f"{words} {byte_total}")
""",
        "rust": """\
fn main() {
    let text = "  Alpha,beta,λ  \\n".repeat(10_000);
    let mut words = 0usize;
    let mut bytes = 0usize;
    for line in text.lines() {
        let cleaned = line.trim().to_ascii_lowercase().replace(',', " ");
        words += cleaned.split_whitespace().count();
        bytes += cleaned.len();
    }
    println!("{words} {bytes}");
}
""",
    },
    "cold-start": {
        "expected": b"Hello, world!\n",
        "mo": ROOT / "examples/greet.mo",
        "python": """\
print("Hello, world!")
""",
        "rust": """\
fn main() {
    println!("Hello, world!");
}
""",
    },
}


def run_once(argv, expected, cwd):
    t0 = time.perf_counter_ns()
    res = subprocess.run(argv, cwd=cwd, capture_output=True, timeout=60)
    elapsed_ms = (time.perf_counter_ns() - t0) / 1e6
    if res.returncode != 0 or res.stderr or res.stdout != expected:
        raise RuntimeError(
            f"{argv}: exit {res.returncode}, stdout={res.stdout!r}, stderr={res.stderr!r}, expected={expected!r}"
        )
    return elapsed_ms


def time_alternating(commands, expected, runs, cwd):
    names = list(commands)
    for name in names:
        run_once(commands[name], expected, cwd)
    samples = {name: [] for name in names}
    for index in range(runs):
        offset = index % len(names)
        for name in names[offset:] + names[:offset]:
            samples[name].append(run_once(commands[name], expected, cwd))
    return {
        name: {
            "median_ms": round(statistics.median(vals), 3),
            "min_ms": round(min(vals), 3),
            "max_ms": round(max(vals), 3),
        }
        for name, vals in samples.items()
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mo", type=pathlib.Path, default=ROOT / "target/release/mo")
    parser.add_argument("--runs", type=int, default=7)
    parser.add_argument("--output", type=pathlib.Path, default=None)
    args = parser.parse_args()
    mo_bin = args.mo.resolve()
    if not mo_bin.is_file():
        raise FileNotFoundError(f"missing mo executable: {mo_bin}")

    rows = []
    with tempfile.TemporaryDirectory(prefix="mo-baselines-") as tmp:
        tmp_dir = pathlib.Path(tmp)
        for name, spec in WORKLOADS.items():
            py_file = tmp_dir / f"{name}.py"
            py_file.write_text(spec["python"], encoding="utf-8")

            rs_file = tmp_dir / f"{name}.rs"
            rs_bin = tmp_dir / f"{name}_rs"
            rs_file.write_text(spec["rust"], encoding="utf-8")
            subprocess.run(["rustc", "-O", str(rs_file), "-o", str(rs_bin)], check=True)

            bc_file = tmp_dir / f"{name}.bc"
            subprocess.run([str(mo_bin), "emit", str(spec["mo"]), "-o", str(bc_file)], cwd=ROOT, check=True)

            timings = time_alternating(
                {
                    "mo_source": [str(mo_bin), "run", str(spec["mo"])],
                    "mo_bytecode": [str(mo_bin), "run", str(bc_file)],
                    "python3": [sys.executable, str(py_file)],
                    "rust_opt": [str(rs_bin)],
                },
                spec["expected"],
                args.runs,
                ROOT,
            )
            mo_src = timings["mo_source"]
            mo_bc = timings["mo_bytecode"]
            py_res = timings["python3"]
            rs_res = timings["rust_opt"]

            rows.append({
                "workload": name,
                "mo_source_ms": mo_src,
                "mo_bytecode_ms": mo_bc,
                "python3_ms": py_res,
                "rust_opt_ms": rs_res,
                "mo_bc_vs_python": round(mo_bc["median_ms"] / py_res["median_ms"], 2),
                "mo_bc_vs_rust": round(mo_bc["median_ms"] / rs_res["median_ms"], 2),
            })

    print("| Workload | `mo run .mo` | `mo run .bc` | Python 3 | `rustc -O` | `mo .bc` / Python | `mo .bc` / Rust |")
    print("| --- | --- | --- | --- | --- | --- | --- |")
    for r in rows:
        print(
            f"| {r['workload']} | {r['mo_source_ms']['median_ms']:.2f} ms | "
            f"{r['mo_bytecode_ms']['median_ms']:.2f} ms | {r['python3_ms']['median_ms']:.2f} ms | "
            f"{r['rust_opt_ms']['median_ms']:.2f} ms | {r['mo_bc_vs_python']:.2f}x | {r['mo_bc_vs_rust']:.2f}x |"
        )
    if args.output is not None:
        args.output.write_text(json.dumps({"runs": args.runs, "workloads": rows}, indent=2) + "\n")


if __name__ == "__main__":
    main()
