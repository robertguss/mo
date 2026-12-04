import argparse
import pathlib
import statistics
import subprocess
import time

parser = argparse.ArgumentParser()
parser.add_argument("before", type=pathlib.Path)
parser.add_argument("after", type=pathlib.Path)
args = parser.parse_args()
args.before = args.before.resolve()
args.after = args.after.resolve()
source = pathlib.Path(__file__).resolve().parent
workloads = [
    ("List 10,000", [source / "shared-list-snapshots.mo", "10000"], b"10000 1999000\n"),
    ("List 100,000", [source / "shared-list-snapshots.mo", "100000"], b"100000 1999000\n"),
    ("Map 20,000 (actor)", [source / "shared-map-actors.mo"], b"20000 1999000 400\n"),
]
print("| Workload | v0.9.0 (ms) | Phase 4 (ms) |")
print("| --- | ---: | ---: |")
for name, program, expected in workloads:
    samples = {args.before: [], args.after: []}
    for iteration in range(6):
        binaries = list(samples)
        if iteration % 2:
            binaries.reverse()
        for binary in binaries:
            started = time.perf_counter_ns()
            result = subprocess.run([binary, "run", *program], capture_output=True, timeout=60)
            wall_ms = (time.perf_counter_ns() - started) / 1e6
            if (result.returncode, result.stdout, result.stderr) != (0, expected, b""):
                raise RuntimeError(result)
            if iteration:
                samples[binary].append(wall_ms)
    print(f"| {name} | {statistics.median(samples[args.before]):.3f} | {statistics.median(samples[args.after]):.3f} |")
