#!/usr/bin/env python3
"""Measure the two engine proof gates with release binaries and 11 trials."""

import argparse
import json
import pathlib
import statistics
import subprocess
import tempfile
import time

from compare_baselines import HERE, ROOT, WORKLOADS


def bench(mo, engine):
    result = subprocess.run(
        [mo, "bench", "--engine", engine, "--trials", "11", "--json", HERE / "compute-jit.mo"],
        cwd=ROOT, capture_output=True, text=True, check=True, timeout=120,
    )
    rows = [json.loads(line) for line in result.stdout.splitlines()]
    return {row["result"]["name"]: row["result"] for row in rows if row["record"] == "bench"}


def observed(command, expected):
    start = time.perf_counter_ns()
    result = subprocess.run(command, cwd=ROOT, capture_output=True, check=True, timeout=60)
    elapsed = time.perf_counter_ns() - start
    assert result.stdout == expected and not result.stderr, (command, result)
    return elapsed


def compare_workloads(mo, scratch):
    passed = True
    for name, workload in WORKLOADS.items():
        wire = scratch / f"{name}.bc"
        subprocess.run([mo, "emit", workload["mo"], "-o", wire], cwd=ROOT, check=True)
        commands = {engine: [mo, "run", "--engine", engine, wire] for engine in ("vm", "jit")}
        if name == "cold-start":
            commands["python"] = ["python3", "-c", workload["python"]]
        for argv in commands.values():
            observed(argv, workload["expected"])
        trials = {engine: [] for engine in commands}
        engines = list(commands)
        for index in range(11):
            for engine in engines[index % len(engines):] + engines[:index % len(engines)]:
                trials[engine].append(observed(commands[engine], workload["expected"]))
        medians = {engine: statistics.median(ns) / 1e6 for engine, ns in trials.items()}
        ok = medians["jit"] <= medians["vm"]
        if name == "cold-start":
            ok &= max(trials["jit"]) < min(trials["python"])
        passed &= ok
        detail = ", ".join(f"{engine} {ms:.3f} ms" for engine, ms in medians.items())
        print(f"{name}: {detail} ({'pass' if ok else 'fail'})", flush=True)
    return passed


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mo", type=pathlib.Path, default=ROOT / "target/release/mo")
    mo = parser.parse_args().mo.resolve()
    vm = bench(mo, "vm")
    jit = bench(mo, "jit")
    assert vm.keys() == jit.keys() and len(vm) == 4, (vm.keys(), jit.keys())
    compute_passed = True
    for name, a in vm.items():
        b = jit[name]
        assert a["output"] == b["output"], (name, a["output"], b["output"])
        assert a["vm_instructions"] == b["vm_instructions"], (name, a, b)
        ratio = a["median_ns"] / b["median_ns"]
        ok = ratio >= 2 and a["min_ns"] > b["max_ns"]
        compute_passed &= ok
        print(
            f"{name}: VM {a['median_ns'] / 1e6:.3f} ms "
            f"[{a['min_ns'] / 1e6:.3f}, {a['max_ns'] / 1e6:.3f}], "
            f"JIT {b['median_ns'] / 1e6:.3f} ms "
            f"[{b['min_ns'] / 1e6:.3f}, {b['max_ns'] / 1e6:.3f}], "
            f"{ratio:.2f}x ({'pass' if ok else 'fail'})",
            flush=True,
        )
    with tempfile.TemporaryDirectory(prefix="mo-jit-bench-") as scratch:
        workloads_passed = compare_workloads(mo, pathlib.Path(scratch))
    passed = compute_passed and workloads_passed
    print(f"JIT performance gate: {'pass' if passed else 'fail'}")
    return int(not passed)


if __name__ == "__main__":
    raise SystemExit(main())
