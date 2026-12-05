#!/usr/bin/env python3
"""Exercise the conformance check through its command-line interface."""

import pathlib
import shutil
import subprocess
import sys
import tempfile
import unittest

HEADER = "rule\taccepts\trefuses\tstops\tgap\tdrivers\tcost\tuntestable\n"


class ConformanceCheck(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = pathlib.Path(directory.name)
        for name in ("ci", "docs/reference", "tests/conformance", "tests/golden/good",
                     "tests/errors/e0053"):
            (self.root / name).mkdir(parents=True, exist_ok=True)
        shutil.copyfile(pathlib.Path(__file__).with_name("check_conformance.py"),
                        self.root / "ci/check_conformance.py")
        self.reference = self.root / "docs/reference/README.md"
        self.reference.write_text("## 3. Values\n\nValues never change.\n")
        self.index = self.root / "tests/conformance/rules.tsv"
        self.index.write_text(HEADER + "3/1\tgood\te0053\t\t\n")
        self.snapshot = self.root / "tests/conformance/reference.tsv"
        self.snapshot.write_text("3/1\tValues never change.\n")
        (self.root / "tests/golden/good/main.mo").write_text("module Main\nfn main()\nend\n")
        (self.root / "tests/golden/good/stdout").write_text("")
        (self.root / "tests/errors/e0053/main.mo").write_text("module Main\nx = 1 + true\n")
        (self.root / "tests/errors/e0053/expected").write_text("error E0053: different types\n")

    def command(self, *args):
        return subprocess.run([sys.executable, str(self.root / "ci/check_conformance.py"), *args],
                              capture_output=True, text=True, timeout=10)

    def rejected(self, message):
        result = self.command()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(message, result.stderr)

    def test_valid_index_and_explicit_gap(self):
        result = self.command()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("1 reference rules indexed; 0 have explicit gaps", result.stdout)
        self.index.write_text(HEADER + "3/1\t\t\t\tNeeds a program.\n")
        result = self.command()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("1 have explicit gaps", result.stdout)

    def test_driver_cost_and_untestable_rows_are_not_gaps(self):
        (self.root / "ci/check_x.py").write_text(
            "def alignment(binary):\n    pass\n\nalignment(None)\n")
        heap_test = self.root / "crates/mo-heap/src/lib.rs"
        heap_test.parent.mkdir(parents=True, exist_ok=True)
        heap_test.write_text(
            "#[test]\nfn test_lists() {}\n")
        grammar_mk = self.root / "grammar/Makefile"
        grammar_mk.parent.mkdir(parents=True, exist_ok=True)
        grammar_mk.write_text("grammar: build/mo-grammar\n")
        self.index.write_text(
            HEADER +
            "3/1\t\t\t\t\tci/check_x.py:alignment,grammar/Makefile:grammar\t"
            "crates/mo-heap/src/lib.rs:test_lists,crates/mo-heap/src/lib.rs\tThe real clock varies.\n")
        result = self.command()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("1 reference rules indexed; 0 have explicit gaps; 1 name other drivers; "
                      "1 have cost claims checked for semantics only; 0 have cost measured; "
                      "1 untestable", result.stdout)
        result = self.command("--section", "3")
        self.assertIn("cost (semantics checked, cost not measured): crates/mo-heap/src/lib.rs", result.stdout)

    def test_measured_cost_is_counted_apart(self):
        lower_test = self.root / "crates/mo-lower/src/tests.rs"
        lower_test.parent.mkdir(parents=True, exist_ok=True)
        lower_test.write_text("#[test]\nfn sort_work() {}\n")
        self.index.write_text(HEADER + "3/1\t\t\t\t\t\tmeasured:crates/mo-lower/src/tests.rs:sort_work\n")
        result = self.command()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("0 have cost claims checked for semantics only; 1 have cost measured",
                      result.stdout)
        result = self.command("--section", "3")
        self.assertIn("  cost measured: crates/mo-lower/src/tests.rs:sort_work\n", result.stdout)
        self.assertNotIn("cost not measured", result.stdout)
        self.index.write_text(HEADER + "3/1\t\t\t\t\t\tmeasured:crates/mo-lower/src/tests.rs:sort_wrk\n")
        self.rejected("3/1: no test sort_wrk in crates/mo-lower/src/tests.rs")
        self.index.write_text(HEADER + "3/1\t\t\t\t\t\tmeasured:crates/mo-lower/src/tests.rs\n")
        self.rejected("3/1: measured cost evidence must name a test")

    def test_renamed_or_missing_driver_test_fails(self):
        driver = self.root / "ci/check_x.py"
        driver.write_text("def alignment(binary):\n    pass\n\nalignment(None)\n")
        self.index.write_text(HEADER +
                              "3/1\t\t\t\t\tci/check_x.py:alignment\n")
        self.assertEqual(self.command().returncode, 0)
        driver.write_text("def aligned(binary):\n    pass\n\naligned(None)\n")
        self.rejected("3/1: no test alignment in ci/check_x.py")
        driver.write_text("def alignment(binary):\n    pass\n")
        self.rejected("3/1: no test alignment in ci/check_x.py")
        driver.unlink()
        self.rejected("3/1: missing driver ci/check_x.py")
        self.index.write_text(HEADER +
                              "3/1\t\t\t\t\tci/check_x.py\n")
        self.rejected("3/1: driver evidence must name a test")
        self.index.write_text(HEADER +
                              "3/1\tgood\t\t\t\t\tcrates/mo-heap/src/gone.rs:lists\n")
        self.rejected("3/1: missing driver crates/mo-heap/src/gone.rs")
        heap_test = self.root / "crates/mo-heap/src/lib.rs"
        heap_test.parent.mkdir(parents=True, exist_ok=True)
        heap_test.write_text("fn other() {}\n")
        self.index.write_text(HEADER + "3/1\tgood\t\t\t\t\tcrates/mo-heap/src/lib.rs:lists\n")
        self.rejected("3/1: no test lists in crates/mo-heap/src/lib.rs")
        grammar_mk = self.root / "grammar/Makefile"
        grammar_mk.parent.mkdir(parents=True, exist_ok=True)
        grammar_mk.write_text("grammar-check: x\n")
        self.index.write_text(HEADER +
                              "3/1\t\t\t\t\tgrammar/Makefile:grammar\n")
        self.rejected("3/1: no test grammar in grammar/Makefile")
        (self.root / "lib").mkdir()
        (self.root / "lib/json.mo").write_text("module Json\n\nfn to_decimal(n: Int) : Int\n"
                                               "  n\nend\n")
        module_row = "14/1\t[Json](../../lib/json.mo) decodes values.\n"
        with self.reference.open("a") as stream:
            stream.write("\n## 14. The core library\n\n" + module_row.split("\t", 1)[1])
        with self.snapshot.open("a") as stream:
            stream.write(module_row)
        self.index.write_text(HEADER + "3/1\tgood\n14/1\t\t\t\t\tlib/json.mo:to_decimal\n")
        self.assertEqual(self.command().returncode, 0)
        (self.root / "lib/json.mo").write_text("module Json\n\nfn to_number(n: Int) : Int\n"
                                               "  n\nend\n")
        self.rejected("14/1: no test to_decimal in lib/json.mo")

    def test_registered_cli_driver_counts_and_an_unused_import_does_not(self):
        (self.root / "ci/cli_cases.py").write_text("def example(binary):\n    pass\n")
        check_cli = self.root / "ci/check_cli.py"
        imported = "from cli_cases import example\n"
        self.index.write_text(HEADER + "3/1\t\t\t\t\tci/cli_cases.py:example\n")
        check_cli.write_text(imported + "CHECKS = {fn.__name__: fn for fn in (example,)}\n")
        self.assertEqual(self.command().returncode, 0)
        check_cli.write_text(imported)
        self.rejected("3/1: no test example in ci/cli_cases.py")

    def test_section_report_includes_subsections_and_exact_diagnostics(self):
        self.reference.write_text("## 3. Values\n\nValues never change.\n\n"
                                  "### 3.1 Numbers\n\nNumbers add.\n\n"
                                  "## 4. Bindings\n\nBindings name values.\n")
        self.snapshot.write_text("3/1\tValues never change.\n3.1/1\tNumbers add.\n"
                                 "4/1\tBindings name values.\n")
        with self.index.open("a") as stream:
            stream.write("3.1/1\tgood\t\t\t\n4/1\tgood\t\t\t\n")
        diagnostics = self.root / "tests/check/diagnostics"
        diagnostics.mkdir(parents=True)
        (diagnostics / "e0053.diag").write_text("E0053\n")
        result = self.command("--section", "3")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("3/1 Values never change.", result.stdout)
        self.assertIn("3.1/1 Numbers add.", result.stdout)
        self.assertIn("tests/check/diagnostics/e0053.diag", result.stdout)
        self.assertNotIn("Bindings name values.", result.stdout)
        result = self.command("--section", "30")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("unknown section: 30", result.stderr)

    def test_unmapped_rule_and_empty_row_fail(self):
        self.index.write_text(HEADER)
        self.rejected("reference rules with no entry: 3/1")
        self.index.write_text(HEADER + "3/1\t\t\t\t\n")
        self.rejected("no program or gap explanation")

    def test_reference_addition_or_change_requires_review(self):
        self.reference.write_text("## 3. Values\n\nValues sometimes change.\n")
        self.rejected("reference changed")
        self.reference.write_text("## 3. Values\n\nValues never change.\n\nAnother rule.\n")
        self.rejected("reference changed")

    def test_missing_program_output_and_exact_error_fail(self):
        program = self.root / "tests/golden/good/main.mo"
        program.unlink()
        self.rejected("missing source")
        program.write_text("module Main\n")
        output = self.root / "tests/golden/good/stdout"
        output.unlink()
        self.rejected("missing exact output")
        output.write_text("")
        (self.root / "tests/errors/e0053/expected").unlink()
        self.rejected("missing exact error")

    def test_wrong_verdict_and_duplicate_fail(self):
        status = self.root / "tests/golden/good/status"
        status.write_text("70\n")
        self.rejected("wrong status for accepts")
        status.unlink()
        with self.index.open("a") as stream:
            stream.write("3/1\tgood\t\t\t\n")
        self.rejected("duplicate rule")

    def test_inventory_includes_bullets_tables_and_text_not_example_comments(self):
        self.reference.write_text(
            "## 2. Source\n\n### 2.3 Names\n\n- First line\n  continues.\n- Second rule.\n\n"
            "<!-- mo-example: fragment -->\n"
            "```mo\n## Not a section\nmodule Demo\n```\n\n"
            "<!-- mo-example: error E0053 -->\n"
            "```mo\nmodule Demo\nx = 1 + true\n```\n\n"
            "```text\nfn var\n```\n\n| Type | Values |\n| --- | --- |\n| `Int` | whole |\n\n"
            "## Appendix B. Grammar\n\nA final rule.\n")
        result = self.command("--inventory")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout,
                         "2.3/1\t- First line continues.\n2.3/2\t- Second rule.\n"
                         "2.3/3\tfn var\n2.3/4\t| `Int` | whole |\nB/1\tA final rule.\n")

    def test_bidirectional_cli_grammar_and_stdlib_checks(self):
        reference = (
            "## 13. Command\n\n### 13.4 The `mo` command\n\n"
            "Use `mo check FILE` or `mo fetch`.\n\n"
            "## 14. The core library\n\n"
            "**[Json](../../lib/json.mo)** decodes values. "
            "[Arvo.Tools](../../lib/arvo/tools.mo) provides tools.\n\n"
            "## Appendix B. Grammar\n\n"
            "Summary below.\n\n"
            "```text\nstatement = \"fn\" name \"durable\"\n```\n"
        )

        def write_reference(source):
            self.reference.write_text(source)
            inventory = self.command("--inventory")
            self.assertEqual(inventory.returncode, 0, inventory.stderr)
            self.snapshot.write_text(inventory.stdout)

        write_reference(reference)
        self.index.write_text(
            HEADER
            + "13.4/1\tgood\t\t\t\n"
            + "14/1\tgood\t\t\t\n"
            + "B/1\tgood\t\t\t\n"
            + "B/2\tgood\t\t\t\n"
        )
        cli_path = self.root / "crates/mo-cli/src/cli.rs"
        cli_path.parent.mkdir(parents=True, exist_ok=True)
        commands = ('const COMMAND_NAMES: &[(&[u8], Command)] = &[(b"check", Command::Check)];\n'
                    'fn parse() { if command == b"fetch" {} }\n')
        cli_path.write_text(commands)
        grammar_path = self.root / "grammar/mo.y"
        grammar_path.parent.mkdir(parents=True, exist_ok=True)
        grammar = '%token NAME "name"\n%token FN "fn" DURABLE "durable"\n%%\nstart : ;\n'
        grammar_path.write_text(grammar)
        lib_dir = self.root / "lib"
        (lib_dir / "arvo").mkdir(parents=True)
        (lib_dir / "json.mo").write_text("module Json\n")
        (lib_dir / "arvo/tools.mo").write_text("module Arvo.Tools\n")
        result = self.command()
        self.assertEqual(result.returncode, 0, result.stderr)

        cli_path.write_text(commands.replace("Command::Check)", 'Command::Check), (b"run", Command::Run)'))
        self.rejected("CLI commands: missing ['run']; not shipped []")
        cli_path.write_text(commands)

        write_reference(reference.replace("`mo fetch`", "`mo index`"))
        self.rejected("CLI commands: missing ['fetch']; not shipped ['index']")
        write_reference(reference.replace('"durable"', '"imaginary"'))
        self.rejected("grammar keywords: missing ['durable']; not shipped ['imaginary']")
        write_reference(reference)

        (lib_dir / "arvo/extra.mo").write_text("module Arvo.Extra\n")
        self.rejected("missing [('Arvo.Extra', 'lib/arvo/extra.mo')]; not shipped []")
        (lib_dir / "arvo/extra.mo").unlink()

        write_reference(reference.replace("[Arvo.Tools]", "[Arvo.Invented]"))
        self.rejected("missing [('Arvo.Tools', 'lib/arvo/tools.mo')]; "
                      "not shipped [('Arvo.Invented', 'lib/arvo/tools.mo')]")
        write_reference(reference.replace("provides tools.", "provides tools. "
                                          "[Zeta](../../lib/zeta.mo)."))
        self.rejected("not shipped [('Zeta', 'lib/zeta.mo')]")


if __name__ == "__main__":
    unittest.main()
