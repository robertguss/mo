import argparse
import json
import os
import pathlib
import platform
import statistics
import subprocess
import sys
import tempfile
import time

from compare_baselines import ROOT, WORKLOADS

NODE = {
    "list-building": """
const values = [];
let sum = 0;
for (let i = 0; i < 100000; i++) values.push(i);
for (const value of values) sum += value;
console.log(values.length, sum);
""",
    "map-updates": """
const counts = new Map();
for (let i = 0; i < 100000; i++) {
    const key = i % 1000;
    counts.set(key, (counts.get(key) ?? 0) + 1);
}
let sum = 0;
for (const count of counts.values()) sum += count;
console.log(counts.size, sum, counts.get(999));
""",
    "text-processing": r"""
const text = "  Alpha,beta,λ  \n".repeat(10000);
let words = 0, bytes = 0;
for (const line of text.slice(0, -1).split("\n")) {
    const buf = Buffer.from(line.trim(), "utf8");
    for (let i = 0; i < buf.length; i++) {
        const b = buf[i];
        if (b >= 65 && b <= 90) buf[i] = b + 32;
        else if (b === 44) buf[i] = 32;
    }
    bytes += buf.length;
    let inWord = false;
    for (let i = 0; i < buf.length; i++) {
        const b = buf[i];
        const ws = b === 32 || b === 9 || b === 13 || b === 10;
        if (!ws && !inWord) { words++; inWord = true; }
        else if (ws) { inWord = false; }
    }
}
console.log(words, bytes);
""",
    "cold-start": 'console.log("Hello, world!");\n',
}


def sample(argv, expected, rss_path):
    started = time.perf_counter_ns()
    if sys.platform == "linux":
        wrapper = ["/usr/bin/time", "-f", "%M", "-o", str(rss_path)]
    elif sys.platform == "darwin":
        wrapper = ["/usr/bin/time", "-l"]
    else:
        raise RuntimeError("RSS measurement requires Linux or macOS")
    result = subprocess.run([*wrapper, *argv], cwd=ROOT, capture_output=True, timeout=60)
    wall_ms = (time.perf_counter_ns() - started) / 1e6
    stderr = result.stderr
    if sys.platform == "linux":
        rss_kib = int(rss_path.read_text())
    else:
        stderr, separator, usage = stderr.partition(b"maximum resident set size")
        if not separator:
            raise RuntimeError(f"missing RSS sample: {stderr!r}")
        rss_kib = int(stderr.rsplit(maxsplit=1)[1]) / 1024
        stderr = b"" if len(stderr.splitlines()) == 2 else stderr
    if (result.returncode, result.stdout, stderr) != (0, expected, b""):
        raise RuntimeError(f"{argv}: {result.returncode}, {result.stdout!r}, {stderr!r}")
    return {"wall_ms": wall_ms, "peak_rss_kib": rss_kib}


def main():
    parser = argparse.ArgumentParser(description="Measure matching programs in Mo, Python, Node, and Rust.")
    parser.add_argument("--mo", type=pathlib.Path, default=ROOT / "target/release/mo")
    parser.add_argument("--runs", type=int, default=7)
    parser.add_argument("--output", type=pathlib.Path)
    args = parser.parse_args()
    if args.runs < 5:
        parser.error("--runs must be at least 5")
    mo = args.mo.resolve()
    load_before = os.getloadavg()
    rows = []
    with tempfile.TemporaryDirectory(prefix="mo-polyglot-") as temporary:
        folder = pathlib.Path(temporary)
        for name, spec in WORKLOADS.items():
            py = folder / f"{name}.py"
            js = folder / f"{name}.mjs"
            rs = folder / f"{name}.rs"
            py.write_text(spec["python"])
            js.write_text(NODE[name])
            rs.write_text(spec["rust"])
            native = folder / "standalone"
            rust = folder / "rust"
            subprocess.run([mo, "build", spec["mo"], "-o", native], check=True, cwd=ROOT)
            subprocess.run(["rustc", "--crate-name", "workload", "-O", rs, "-o", rust], check=True)
            commands = {
                "mo run": [mo, "run", spec["mo"]],
                "mo build": [native],
                "Python 3": [sys.executable, py],
                "Node.js": ["node", js],
                "Rust": [rust],
            }
            samples = {key: [] for key in commands}
            for iteration in range(args.runs + 1):
                order = list(commands) if iteration % 2 else list(reversed(commands))
                for key in order:
                    measurement = sample(commands[key], spec["expected"], folder / "rss")
                    if iteration:
                        samples[key].append(measurement)
            for key, values in samples.items():
                rows.append({
                    "workload": name,
                    "runtime": key,
                    "median_ms": statistics.median(row["wall_ms"] for row in values),
                    "peak_rss_kib": max(row["peak_rss_kib"] for row in values),
                    "samples": values,
                })
    print("| Workload | Runtime | Median wall (ms) | Peak RSS (KiB) |")
    print("| --- | --- | ---: | ---: |")
    for row in rows:
        print(f"| {row['workload']} | {row['runtime']} | {row['median_ms']:.3f} | {row['peak_rss_kib']:.0f} |")
    if args.output:
        versions = {
            name: subprocess.check_output(argv, text=True).strip()
            for name, argv in {
                "mo": [mo, "--version"],
                "python": [sys.executable, "--version"],
                "node": ["node", "--version"],
                "rustc": ["rustc", "--version"],
            }.items()
        }
        args.output.write_text(json.dumps({
            "platform": platform.platform(),
            "cpu_count": os.cpu_count(),
            "cpu_affinity": sorted(os.sched_getaffinity(0)) if hasattr(os, "sched_getaffinity") else None,
            "load_before": load_before,
            "load_after": os.getloadavg(),
            "runs": args.runs,
            "versions": versions,
            "measurements": rows,
        }, indent=2) + "\n")


if __name__ == "__main__":
    main()
