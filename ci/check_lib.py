#!/usr/bin/env python3
"""Run every library file's examples, promises and tests through mo test.

Run from any directory: python3 ci/check_lib.py MO
"""

import argparse
import pathlib
import subprocess
import sys

root = pathlib.Path(__file__).resolve().parent.parent


def main(argv):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("executable")
    parser.add_argument("--seconds", type=int)
    args = parser.parse_args(argv)
    binary = str(pathlib.Path(args.executable).resolve())
    budget = [] if args.seconds is None else ["--seconds", str(args.seconds)]
    sources = sorted((root / "lib").rglob("*.mo")) + sorted(
        path for src in (root / "packages").glob("*/src") for path in src.rglob("*.mo")
    )
    if not sources:
        raise SystemExit("no library or package files found in lib/ or packages/")
    failed = []
    for source in sources:
        path = str(source.relative_to(root))
        print(f"==> mo test {path}", flush=True)
        try:
            result = subprocess.run([binary, "test", path, *budget], cwd=root, timeout=240)
        except subprocess.TimeoutExpired:
            print(f"{path}: mo test timed out after 240 s", file=sys.stderr)
            failed.append(path)
            continue
        if result.returncode != 0:
            print(f"{path}: mo test exited {result.returncode}", file=sys.stderr)
            failed.append(path)
    if failed:
        raise SystemExit(f"library tests failed: {', '.join(failed)}")
    print(f"all {len(sources)} library files passed mo test")


if __name__ == "__main__":
    main(sys.argv[1:])
