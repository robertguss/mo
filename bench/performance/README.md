# Release command timings

MO-122 records the thirteen samples and three small Mo workloads on the pure-Rust toolchain.
This is a baseline, not a speedup claim or a new CI gate.

## Recorded baseline

[results.json](results.json) contains the raw runs from 1 December 2026 at 23:55 UTC.
The checkout was at `04e806e2` with a modified `measure.py` and an untracked
`compare_baselines.py`. The recorded harness hash matches the script as first
committed in `75d90cc3`. The run used a prebuilt executable, identified by the
recorded binary hash; its build command was not captured.
The machine exposed eight logical CPUs and 32,854,140 KiB of RAM, with an AMD EPYC 9554P
64-Core Processor. The host ran Linux 6.12.115-x86_64, with `rustc` and `cargo` 1.97.1
and Python 3.15.2 installed. All eight CPUs were in the process affinity set. The cgroup quota was
not exposed. One-minute load averages were 0.99 before and 1.07 after the serial run.

All values below are milliseconds, shown as median [minimum, maximum] over nine runs.
All 370 invocations passed output validation, including 37 warmups and 333 recorded runs.

| Sample | `mo check` | `mo run` | `mo test` |
| --- | --- | --- | --- |
| account.mo | 28.418 [27.938, 30.358] | n/a | 57.415 [56.683, 65.658] |
| desktop-counter.mo *(historical; removed in Phase 5)* | 40.615 [39.833, 42.747] | n/a | 119.607 [115.908, 127.402] |
| expenses.mo | 29.218 [28.621, 29.826] | 49.119 [47.810, 53.325] | 52.925 [51.479, 61.087] |
| find.mo | 28.531 [28.079, 31.465] | 45.698 [44.435, 46.990] | 51.019 [49.017, 56.688] |
| greet.mo | 27.036 [26.393, 31.161] | 41.829 [40.742, 42.499] | 44.647 [43.643, 49.017] |
| inventory.mo | 30.938 [30.521, 41.869] | 52.667 [50.507, 55.730] | 56.503 [55.086, 59.385] |
| job-queue.mo | 32.533 [32.191, 36.840] | n/a | 67.113 [64.466, 73.007] |
| json-query.mo | 27.995 [26.993, 29.244] | 43.643 [42.023, 48.774] | 46.244 [45.197, 54.425] |
| kv.mo | 30.312 [29.639, 57.342] | 50.339 [49.476, 55.558] | 55.105 [54.429, 100.296] |
| notes-tool.mo | 28.084 [27.135, 30.431] | n/a | 47.973 [47.443, 49.061] |
| rate-limit.mo | 28.456 [27.053, 29.835] | n/a | 94.293 [92.508, 102.007] |
| todo.mo | 29.524 [29.154, 31.967] | 47.931 [47.183, 51.142] | 53.034 [51.241, 61.790] |
| wc.mo | 28.398 [27.362, 37.404] | 44.000 [42.978, 49.789] | 46.813 [46.290, 51.532] |

| Benchmark | `mo run` wall time | Median user + system CPU time |
| --- | --- | --- |
| list-building.mo | 98.937 [96.848, 105.871] | 96.200 |
| map-updates.mo | 152.385 [150.629, 160.854] | 150.282 |
| text-processing.mo | 59.166 [58.245, 62.303] | 57.975 |


## Load-time JIT gate

Build both release drivers with the JIT feature, then run the parity and performance checks.

```sh
cargo build --release -p mo-cli -p mo-fe --features mo-fe/jit
python3 ci/check_jit_differential.py target/release/mo-fe --count 1000
python3 bench/performance/check_jit.py --mo target/release/mo
```

The performance check runs `mo bench --engine vm --trials 11` and
`mo bench --engine jit --trials 11` on `compute-jit.mo`. It compares output and
instruction counts, then requires at least 2× median speedup with disjoint trial
ranges. It also alternates engines on the four emitted bytecode workloads and
requires equal or faster JIT medians. Cold start has an additional disjoint-range
comparison with CPython.

On the x86-64 Linux validation host, all 1,000 generated Core seeds, 1 Core fixture,
and 187 runnable source goldens matched with 0 divergences. All 8 benchmarks in the
11-trial performance gate passed with non-overlapping ranges on every compute benchmark:

| Workload | VM median `[min, max]` | JIT median `[min, max]` | VM / JIT |
| --- | ---: | ---: | ---: |
| Recursive Fibonacci | 55.028 ms `[54.081, 71.382]` | 2.002 ms `[1.964, 2.074]` | 27.49× |
| Float kernel | 114.162 ms `[111.988, 122.950]` | 2.045 ms `[2.034, 2.145]` | 55.83× |
| Prime sieve | 18.364 ms `[18.182, 19.428]` | 7.699 ms `[7.676, 7.764]` | 2.39× |
| State machine | 57.193 ms `[56.612, 69.348]` | 19.595 ms `[19.250, 20.079]` | 2.92× |
| List building | 28.475 ms | 18.069 ms | 1.58× |
| Map updates | 22.350 ms | 19.092 ms | 1.17× |
| Text processing | 17.363 ms | 17.083 ms | 1.02× |
| Cold start | 6.789 ms | 6.352 ms | 1.07× |

CPython's cold-start median was 9.819 ms (non-overlapping above JIT's max). The
production default is now `jit` on JIT-enabled `x86_64` and `aarch64` builds, with
`--engine vm` available everywhere and recording, replay, rewind, statecharts,
simulation, and coverage remaining on the canonical VM oracle.

## Cross-language baselines

[compare_baselines.py](compare_baselines.py) runs equivalent workloads across `mo run` (from source `.mo` and precompiled `.bc`), Python 3, and optimized Rust (`rustc -O`). Seven recorded runs per entry after one warmup on `rustc 1.97.1` and Python `3.15.2`:

| Workload | `mo run .mo` | `mo run .bc` | Python 3 | `rustc -O` | `mo .bc` / Python | `mo .bc` / Rust |
| --- | --- | --- | --- | --- | --- | --- |
| list-building | 99.10 ms | 61.41 ms | 16.30 ms | 1.19 ms | 3.77x | 51.61x |
| map-updates | 152.41 ms | 118.84 ms | 23.45 ms | 1.75 ms | 5.07x | 68.03x |
| text-processing | 61.09 ms | 24.04 ms | 14.92 ms | 1.42 ms | 1.61x | 16.98x |
| cold-start | 44.11 ms | 4.54 ms | 9.28 ms | 0.71 ms | 0.49x | 6.40x |

In this run, precompiled `.bc` cold-start (`4.54 ms`) took about half as long
as Python 3 (`9.28 ms`). End to end, the precompiled list and map workloads
took 3.8x–5.1x as long as CPython and 52x–68x as long as optimized Rust.
These timings do not isolate the cost of individual VM operations.

## Phase 6 Milestone 6.1 results (VM/collection optimization + zero-`unsafe` multi-core scheduler)

Measured on the same Apple Silicon macOS host comparing the pre-6.1 release binary (`15aa98a0`, 7 runs) against the post-6.1 release binary (9 runs via `python3 bench/performance/compare_baselines.py --mo target/release/mo --runs 9`) and `mo bench --trials 11`:

| Workload | Pre-6.1 `mo .bc` | Post-6.1 `mo .bc` `[min, max]` | Python 3 `[min, max]` | `mo .bc` / Python | Speedup vs Pre-6.1 |
| --- | --- | --- | --- | --- | --- |
| list-building | 49.77 ms | 21.15 ms `[20.57, 22.06]` | 25.83 ms `[24.37, 27.66]` | 0.82x (non-overlapping) | 2.35x |
| map-updates | 87.39 ms | 20.67 ms `[20.18, 21.36]` | 31.06 ms `[29.62, 42.09]` | 0.67x (non-overlapping) | 4.23x |
| text-processing | 22.15 ms | 17.25 ms `[16.44, 18.08]` | 27.55 ms `[25.31, 28.97]` | 0.63x (non-overlapping) | 1.28x |
| cold-start | 8.76 ms | 11.27 ms `[10.40, 12.54]` | 23.37 ms `[21.47, 25.80]` | 0.48x (non-overlapping) | — |

In-process `mo bench --trials 11` (isolating VM + heap + stdlib without OS process launch):

| Benchmark | Pre-6.1 median | Post-6.1 median | Speedup | Heap allocs (before → after) |
| --- | --- | --- | --- | --- |
| `bench_list_building` | 41.267 ms | 10.549 ms | 3.91x | 12,148 → 3,232 |
| `bench_map_updates` | 81.511 ms | 11.460 ms | 7.11x | 1,414 → 1,379 |
| `bench_text_processing` | 11.933 ms | 5.766 ms | 2.07x | 80,328 → 70,328 |

Multi-core thread-per-core `Scheduler` scaling (8 CPU-bound spawned processes × 400,000 iterations, zero `unsafe` across all 17 crates, 5 runs per setting):

| Flag | Median wall time `[min, max]` | Speedup vs `--schedulers 1` |
| --- | --- | --- |
| `--schedulers 1` | 234.00 ms `[228.59, 493.83]` | 1.00x |
| `--schedulers 2` | 122.19 ms `[121.66, 123.59]` | 1.91x |
| `--schedulers 4` | 67.91 ms `[67.71, 68.69]` | 3.45x |
| `--schedulers 8` | 40.77 ms `[40.64, 41.27]` | 5.74x |

## Reproduce

From the repository root, with Cargo (`rustc`), Python 3, and a Linux host:

```sh
python3 bench/performance/measure.py --output /tmp/mo-timings.json
python3 bench/performance/compare_baselines.py --mo target/release/mo
```

Run without other builds, tests, or benchmarks. Unless `--mo PATH` is given, `measure.py`
rebuilds the release binary before timing starts and measures the executable reported by Cargo:

```sh
cargo build --release --bin mo
```

The script prints milliseconds and writes JSON with all individual wall, user CPU, and
system CPU times in seconds. It records the Git commit, dirty status, source and binary
hashes, build command, `rustc`/`cargo` versions, kernel, CPU, memory, CPU affinity, and
load averages. For a prebuilt binary, the build command and compiler fields are null.
`cpu_max: null` means that the host does not expose the cgroup CPU quota file.

## Method

Each row has one unrecorded warmup and nine recorded invocations. `--runs N` changes the
recorded count and requires at least five. Jobs run serially in rounds, with the order
reversed on alternate rounds. The page cache is warm, but each invocation is a new process.
There is no CPU pinning, frequency control, cache flush, or subtraction of process overhead.

Wall time uses Python's `perf_counter_ns` immediately around `subprocess.run`. It includes
process startup, source loading, output capture, and all compiler and VM work performed
by that command. A plain check validates lowering but skips bytecode execution unless it
has promise anchors to validate. Validation and summary calculations are outside the timed
interval. CPU times use differences in `getrusage(RUSAGE_CHILDREN)` around each invocation.
Build time and profiling runs are excluded.

Every invocation must exit 0, have empty stderr, and match expected stdout byte for byte.
An error, timeout, or output mismatch aborts without writing a new results file. Sample
outputs, arguments, and stdin come from `tests/golden/`. All thirteen have check and test
times. Eight also have run times using the golden workloads named in `RUN_CASES` in the
script. The other five are library modules or GUI samples without `main`, so running them
without a harness would measure an E0079 rejection. `todo list` runs in a temporary empty
working directory and cannot read a developer's saved to-do list. These tiny golden inputs
are correctness examples, not large application-throughput workloads. Test times include all
examples, generated promise cases, and tests under the CLI's default settings.

The three benchmark outputs are derived independently of the implementation:

| Program | Work per invocation | Expected stdout |
| --- | --- | --- |
| `list-building.mo` | Append integers 0 through 99,999 to an initially empty list, then sum it. | `100000 4999950000` |
| `map-updates.mo` | Increment 1,000 integer keys over 100,000 updates, then sum the counts and read key 999. | `1000 100000 100` |
| `text-processing.mo` | Generate 10,000 lines, trim, lowercase ASCII, replace commas, split words, and count UTF-8 bytes. | `30000 130000` |

The list sum is 100,000 × 99,999 / 2. Each map key has 100 updates. Each cleaned text line
is `alpha beta λ`, with three words and 13 UTF-8 bytes. The generated input is 170,000 bytes.
Input generation and consumption of the results both occur inside the timed command.

## Profiling separately

For attribution only, inspect release VM symbols under `perf` (with `CARGO_PROFILE_RELEASE_DEBUG=true`):

```sh
CARGO_PROFILE_RELEASE_DEBUG=true cargo build --release --bin mo
perf record -g -- target/release/mo run bench/performance/map-updates.mo
perf report
```

The baseline results keep pure release-profile timings separate from profiler runs.
The measurements do not justify another timing threshold. One host and warm-cache runs do
not establish cross-machine stability. The existing drivers gate remains unchanged and measures
the best of five `mo check` invocations against 0.1 seconds. It is not the median
release-build statistic recorded here.

## Polyglot comparison (Phase 6: VM/collection opts + Cranelift JIT default)

Recorded on `x86_64` Linux (`6.12.115-x86_64`, 8 logical CPUs) with `mo 0.9.5` (Cranelift JIT default), Python `3.15.2`, Node.js `v26.13.1`, and `rustc 1.100.0` via `python3 bench/performance/compare_languages.py --mo target/release/mo` (1 warmup + 7 measured launches per runtime):

| Workload | Runtime | Median wall (ms) | Peak RSS (KiB) |
| --- | --- | ---: | ---: |
| list-building | mo run | 74.872 | 30836 |
| list-building | mo build | 14.089 | 12908 |
| list-building | Python 3 | 18.210 | 15936 |
| list-building | Node.js | 35.374 | 60652 |
| list-building | Rust | 2.208 | 3056 |
| map-updates | mo run | 79.271 | 30996 |
| map-updates | mo build | 15.742 | 11584 |
| map-updates | Python 3 | 22.309 | 12080 |
| map-updates | Node.js | 28.497 | 54252 |
| map-updates | Rust | 2.608 | 2300 |
| text-processing | mo run | 77.305 | 30964 |
| text-processing | mo build | 13.014 | 13188 |
| text-processing | Python 3 | 16.632 | 13536 |
| text-processing | Node.js | 39.639 | 59988 |
| text-processing | Rust | 2.198 | 2356 |
| cold-start | mo run | 71.733 | 28256 |
| cold-start | mo build | 3.185 | 8252 |
| cold-start | Python 3 | 11.780 | 11836 |
| cold-start | Node.js | 25.899 | 47764 |
| cold-start | Rust | 1.626 | 2308 |

Standalone `mo build` beats both CPython and Node.js on median wall time and peak RSS across all four workloads (`5.1×` faster on `list-building` and `8.1×` faster on `map-updates` than the pre-Phase-6 snapshot below).

## Pre-Phase-6 v0.9.5 historical snapshot

The output-checked workloads in [compare_languages.py](compare_languages.py) run
the same list, map, text, and process-start examples in Mo, Python, Node.js, and
optimized Rust. The Mo rows include direct execution from source and launch of a
standalone binary produced by `mo build`. Builds are outside the timed region.
Each runtime has one warmup and seven measured launches. The reported memory is
the maximum peak RSS among the measured processes.

```sh
python3 bench/performance/compare_languages.py --mo target/release/mo --output /tmp/mo-polyglot.json
python3 bench/performance/compare_snapshots.py /path/to/mo-v0.9.0 target/release/mo
```

[Individual measurements](results-v0.9.5.json) were recorded on Linux with Python 3.15.2, Node.js 26.13.1, and rustc 1.98.1. The timing wrapper launches a fresh process with a warm filesystem cache.

| Workload | Runtime | Median wall (ms) | Peak RSS (KiB) |
| --- | --- | ---: | ---: |
| list-building | mo run | 120.803 | 27144 |
| list-building | mo build | 71.696 | 9988 |
| list-building | Python 3 | 24.159 | 15868 |
| list-building | Node.js | 36.761 | 61076 |
| list-building | Rust | 2.068 | 3128 |
| map-updates | mo run | 176.806 | 24392 |
| map-updates | mo build | 127.660 | 7160 |
| map-updates | Python 3 | 23.218 | 11900 |
| map-updates | Node.js | 31.156 | 54968 |
| map-updates | Rust | 2.524 | 2308 |
| text-processing | mo run | 68.425 | 24588 |
| text-processing | mo build | 22.417 | 8764 |
| text-processing | Python 3 | 16.789 | 13364 |
| text-processing | Node.js | 39.660 | 60284 |
| text-processing | Rust | 2.214 | 2428 |
| cold-start | mo run | 50.287 | 24288 |
| cold-start | mo build | 2.704 | 6900 |
| cold-start | Python 3 | 10.718 | 11772 |
| cold-start | Node.js | 24.384 | 47996 |
| cold-start | Rust | 1.541 | 2304 |

The shared collection workloads keep the previous value alive across each of 2,000
updates and verify the old values in a checksum. The map updates run inside an
actor handler, with one call to populate state and one to apply the updates.
Below are five-run medians from the Linux runner pinned to one logical CPU.
Times include compilation and process startup. The baseline is the v0.9.0
source tree at `4209b774`; the candidate binary includes Slices 4.1–4.4.

| Workload | v0.9.0 (ms) | Phase 4 (ms) |
| --- | ---: | ---: |
| List 10,000 | 537.766 | 60.618 |
| List 100,000 | 5074.193 | 94.228 |
| Map 20,000 (actor) | 2064.355 | 106.793 |

The `measure.py` driver also records both snapshot programs and the startup of a
standalone greeting executable. The [head-to-head task suite](../head-to-head/README.md)
covers 30 capability and correctness cases, graded separately from these timings.
