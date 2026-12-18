#!/usr/bin/env python3
import argparse
import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
LOAD_RS = ROOT / "crates/mo-check/src/load.rs"
LIB_DIR = ROOT / "lib"
REFERENCE_MD = ROOT / "docs/reference/README.md"
CONFORMANCE_TSV = ROOT / "tests/conformance/reference.tsv"


def parse_on_use_modules() -> list[str]:
    text = LOAD_RS.read_text(encoding="utf-8")
    match = re.search(
        r"pub const ON_USE_LIBRARY_MODULES:\s*\[&str;\s*\d+\]\s*=\s*\[(.*?)\];",
        text,
        re.S,
    )
    if not match:
        raise RuntimeError(f"Could not find ON_USE_LIBRARY_MODULES in {LOAD_RS}")
    modules = re.findall(r'"([A-Z][A-Za-z0-9.]*)"', match.group(1))
    if not modules:
        raise RuntimeError("ON_USE_LIBRARY_MODULES parsed empty")
    return sorted(set(modules))


def parse_lib_modules() -> list[str]:
    modules: list[str] = []
    for path in sorted(LIB_DIR.glob("*.mo")):
        first_line = path.read_text(encoding="utf-8").splitlines()[0].strip()
        match = re.match(r"^module\s+([A-Z][A-Za-z0-9.]*)$", first_line)
        if not match:
            raise RuntimeError(f"Unexpected module header in {path}: {first_line!r}")
        modules.append(match.group(1))
    return sorted(set(modules))


def format_backtick_list(names: list[str], conjunction: str) -> str:
    quoted = [f"`{name}`" for name in names]
    if len(quoted) == 1:
        return quoted[0]
    return ", ".join(quoted[:-1]) + f" {conjunction} " + quoted[-1]


def expected_sentences(on_use: list[str], all_lib: list[str]) -> str:
    on_use_list = format_backtick_list(on_use, "and")
    all_lib_list = format_backtick_list(all_lib, "or")
    return (
        f"The library's {on_use_list} modules are used the same way. "
        f"Every library module reserves its name, so a program can't declare a module named {all_lib_list}. "
        "The built-in `Actor` module also reserves its name."
    )


def replace_section(text: str, replacement: str) -> str:
    pattern = re.compile(
        r"The\s+library's\s+.*?The\s+built-in\s+`Actor`(?:\s+and\s+`Sqlite`)?\s+modules?\s+also\s+reserves?\s+(?:their\s+names|its\s+name)\.",
        re.S,
    )
    updated, count = pattern.subn(replacement, text, count=1)
    if count != 1:
        raise RuntimeError("Could not locate §10.3 reserved-modules sentences")
    return updated


def main() -> int:
    parser = argparse.ArgumentParser(description="Verify or sync Reference §10.3 reserved modules.")
    group = parser.add_mutually_exclusive_group()
    group.add_argument("--check", action="store_true", help="Fail if Reference §10.3 or conformance TSV is out of sync")
    group.add_argument("--write", action="store_true", help="Rewrite §10.3 in docs/reference/README.md and tests/conformance/reference.tsv")
    args = parser.parse_args()

    on_use = parse_on_use_modules()
    all_lib = parse_lib_modules()
    missing_from_lib = sorted(set(on_use) - set(all_lib))
    if missing_from_lib:
        print(f"ON_USE_LIBRARY_MODULES entries missing from lib/: {missing_from_lib}", file=sys.stderr)
        return 1

    expected = expected_sentences(on_use, all_lib)
    ref_text = REFERENCE_MD.read_text(encoding="utf-8")
    new_ref_text = replace_section(ref_text, expected)

    tsv_lines = CONFORMANCE_TSV.read_text(encoding="utf-8").splitlines()
    found_rule = False
    new_tsv_lines: list[str] = []
    for line in tsv_lines:
        if line.startswith("10.3/1\t"):
            found_rule = True
            new_tsv_lines.append(replace_section(line, expected))
        else:
            new_tsv_lines.append(line)
    if not found_rule:
        raise RuntimeError("Could not find rule 10.3/1 in tests/conformance/reference.tsv")
    new_tsv_text = "\n".join(new_tsv_lines) + "\n"
    old_tsv_text = CONFORMANCE_TSV.read_text(encoding="utf-8")

    if args.write:
        REFERENCE_MD.write_text(new_ref_text, encoding="utf-8")
        CONFORMANCE_TSV.write_text(new_tsv_text, encoding="utf-8")
        print(
            f"Synced §10.3 reserved modules: {len(on_use)} on-use modules, {len(all_lib)} total lib/ modules (+ built-in Actor)"
        )
        return 0

    problems: list[str] = []
    if ref_text != new_ref_text:
        problems.append("docs/reference/README.md §10.3 is out of sync with ON_USE_LIBRARY_MODULES and lib/*.mo")
    if old_tsv_text != new_tsv_text:
        problems.append("tests/conformance/reference.tsv rule 10.3/1 is out of sync with docs/reference/README.md")
    if problems:
        for p in problems:
            print(f"error: {p}", file=sys.stderr)
        print("run: python3 ci/check_reserved_modules.py --write", file=sys.stderr)
        return 1

    print(
        f"Reserved modules sync OK: {len(on_use)} on-use modules, {len(all_lib)} total lib/ modules (+ built-in Actor)"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
