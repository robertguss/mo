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
        ok = medians["jit"] <= medians["vm"] * 1.10
        if name == "cold-start":
            ok &= medians["jit"] < medians["python"]
        passed &= ok
        detail = ", ".join(f"{engine} {ms:.3f} ms" for engine, ms in medians.items())
        print(f"{name}: {detail} ({'pass' if ok else 'fail'})", flush=True)
    return passed


def check_multi_module_cold_start(mo, scratch):
    pkg_dir = scratch / "multi20"
    pkg_dir.mkdir(parents=True, exist_ok=True)
    mod_count = 20
    for idx in range(mod_count):
        mod_name = f"Mod{idx:02d}"
        file_name = f"mod{idx:02d}.mo"
        lines = [f"module {mod_name}", "expose run"]
        if idx > 0:
            lines.append(f"use Mod{idx - 1:02d}")
        for helper in range(8):
            lines.extend([
                f"fn helper_{helper}(x: Int) : Int",
                f"  x + {idx + helper + 1}",
                "end",
            ])
        if idx == 0:
            body = "  helper_0(n) + helper_1(n) + helper_2(n) + helper_3(n)"
        else:
            body = f"  Mod{idx - 1:02d}.run(n) + helper_0(n)"
        lines.extend([
            "fn run(n: Int) : Int",
            body,
            "end",
        ])
        (pkg_dir / file_name).write_text("\n".join(lines) + "\n", encoding="utf-8")

    main_path = pkg_dir / "main.mo"
    main_path.write_text(
        f"module Main\nuse Mod{mod_count - 1:02d}\n\nfn main(console: Console)\n"
        f"  console.print(\"#{{Mod{mod_count - 1:02d}.run(1)}}\")\nend\n",
        encoding="utf-8",
    )
    expected_val = (1 + 1) + (1 + 2) + (1 + 3) + (1 + 4) + sum(1 + i + 1 for i in range(1, mod_count))
    expected = f"{expected_val}\n".encode("utf-8")
    wire = scratch / "multi20.bc"
    subprocess.run([mo, "emit", main_path, "-o", wire], cwd=ROOT, check=True)

    commands = {
        "mo": [mo, "run", "--engine", "jit", main_path],
        "bc": [mo, "run", "--engine", "jit", wire],
    }
    for argv in commands.values():
        observed(argv, expected)
    trials = {k: [] for k in commands}
    keys = list(commands)
    for index in range(5):
        for key in keys[index % len(keys):] + keys[:index % len(keys)]:
            trials[key].append(observed(commands[key], expected))
    mo_med = statistics.median(trials["mo"]) / 1e6
    mo_max = max(trials["mo"]) / 1e6
    bc_med = statistics.median(trials["bc"]) / 1e6
    bc_max = max(trials["bc"]) / 1e6
    ok = mo_med < 1000.0 and bc_med < 1000.0
    print(
        f"multi-module-20-cold-start: mo {mo_med:.3f} ms [max {mo_max:.3f} ms], "
        f"bc {bc_med:.3f} ms [max {bc_max:.3f} ms] ({'pass' if ok else 'fail'})",
        flush=True,
    )
    return ok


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
        ok = ratio >= 2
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
        scratch_dir = pathlib.Path(scratch)
        workloads_passed = compare_workloads(mo, scratch_dir)
        multi_passed = check_multi_module_cold_start(mo, scratch_dir)
    passed = compute_passed and workloads_passed and multi_passed
    print(f"JIT performance gate: {'pass' if passed else 'fail'}")
    return int(not passed)


if __name__ == "__main__":
    raise SystemExit(main())
