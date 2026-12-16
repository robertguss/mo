#!/usr/bin/env python3
"""Compare the VM and native engine on Core programs and runnable source goldens."""

import argparse
from concurrent.futures import ThreadPoolExecutor
import os
import pathlib
import subprocess
import sys
import tempfile

sys.dont_write_bytecode = True

from check_core_differential import split

ROOT = pathlib.Path(__file__).resolve().parent.parent


def run_pair(arguments, *, stdin=None):
    results = []
    for engine in ("vm", "jit"):
        result = subprocess.run(
            arguments(engine), cwd=ROOT, input=stdin, capture_output=True, timeout=120
        )
        results.append((result.returncode, result.stdout, result.stderr))
    return results


def core_results(driver, path):
    return run_pair(lambda engine: [driver, "--engine", engine, "--core", path])


def golden_cases():
    for case in sorted((ROOT / "tests/golden").iterdir()):
        if case.is_dir() and read(case / "command", b"run").strip() == b"run":
            yield case


def read(path, default=b""):
    return path.read_bytes() if path.exists() else default


def golden_results(mo, case):
    entry = case / "entry"
    source = (
        entry.read_text().strip() if entry.exists() else (case / "main.mo").relative_to(ROOT)
    )
    args = read(case / "args").decode().splitlines()
    return run_pair(
        lambda engine: [mo, "run", "--engine", engine, source, *args],
        stdin=read(case / "stdin"),
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("driver", type=pathlib.Path)
    parser.add_argument("--count", type=int, default=1000)
    parser.add_argument(
        "--seed-start",
        type=int,
        default=int(os.environ.get("MO_JIT_DIFF_SEED", "0")),
    )
    parser.add_argument("--mo", type=pathlib.Path)
    args = parser.parse_args()
    if args.count < 1:
        parser.error("--count must be positive")
    if args.seed_start < 0:
        parser.error("--seed-start must be non-negative")
    driver = args.driver.resolve()
    mo = args.mo.resolve() if args.mo else driver.with_name("mo")
    core_fixtures = sorted((ROOT / "tests/differential").glob("*.core"))
    goldens = list(golden_cases())

    def compare(rows, *, core):
        divergences = 0
        for name, (vm, jit) in rows:
            supported = vm[0] == 0 or not core
            if not supported or vm != jit:
                print(f"{name}: vm={vm!r}\n{name}: jit={jit!r}", file=sys.stderr)
                divergences += 1
        return divergences

    with tempfile.TemporaryDirectory(prefix="mo-jit-diff-") as tmp:
        tmp = pathlib.Path(tmp)

        def seed_result(seed):
            path = tmp / f"{seed}.core"
            path.write_text(split(seed)[0])
            return f"Core seed {seed}", core_results(driver, path)

        seeds = range(args.seed_start, args.seed_start + args.count)
        with ThreadPoolExecutor(max_workers=4) as pool:
            generated_bad = compare(pool.map(seed_result, seeds), core=True)
            fixtures_bad = compare(
                pool.map(lambda path: (path.name, core_results(driver, path)), core_fixtures),
                core=True,
            )
            golden_bad = compare(
                pool.map(lambda case: (case.name, golden_results(mo, case)), goldens),
                core=False,
            )
    seed_end = args.seed_start + args.count - 1
    print(
        f"VM vs JIT: {generated_bad}/{args.count} generated Core divergences "
        f"(seeds {args.seed_start}..{seed_end})"
    )
    print(f"VM vs JIT: {fixtures_bad}/{len(core_fixtures)} Core fixture divergences")
    print(f"VM vs JIT: {golden_bad}/{len(goldens)} runnable golden divergences")
    return int(bool(generated_bad or fixtures_bad or golden_bad))


if __name__ == "__main__":
    sys.exit(main())
