import json
import os
import pathlib
import shutil
import subprocess
import sys
import tempfile

from cli_common import root, run


def build_and_coverage(binary):
    with tempfile.TemporaryDirectory(prefix="mo-native-") as tmp:
        folder = pathlib.Path(tmp)
        app = folder / "json-query"
        isolated = folder / "isolated"
        isolated.mkdir()
        source = root / "examples/json-query.mo"
        run(binary, ["build", str(source), "-o", str(app), "--json"], 0)
        executable = isolated / app.name
        shutil.copy2(app, executable)
        case = root / "tests/golden/sample-json-query-path"
        launch = [executable, *(case / "args").read_text().splitlines()]
        result = subprocess.run(launch, cwd=isolated, env={"PATH": ""},
                                input=(case / "stdin").read_bytes(), capture_output=True, timeout=10)
        assert (result.returncode, result.stdout, result.stderr) == (
            0, (case / "stdout").read_bytes(), b""), result
        if sys.platform.startswith("linux"):
            assert not any(lib in subprocess.check_output(["ldd", app])
                           for lib in (b"libssl", b"libcrypto", b"libsqlite3"))
            with executable.open("r+b") as file:
                file.seek(-48, os.SEEK_END)
                start = int.from_bytes(file.read(8), "little")
                file.seek(start)
                file.write(b"!")
            refused = subprocess.run(launch, cwd=isolated, env={"PATH": ""},
                                     capture_output=True, timeout=10)
            assert refused.returncode == 1 and b"SHA-256 mismatch" in refused.stderr, refused

        if sys.platform.startswith("linux"):
            assets = folder / "assets"
            assets.mkdir()
            (assets / "token").write_text("embedded")
            (folder / "input").write_text("child ok")
            fixture = folder / "fixture.mo"
            fixture.write_text(
                'module Fixture\n'
                'use Command\n'
                '\n'
                'fn main(command: Command, read: ReadFiles, console: Console) : Result(Int, Command.CommandError)\n'
                '  output = try Command.spec("cat", ["input"]).run_spec(command, 2.seconds)\n'
                '  console.print(output.stdout)\n'
                '  case read.read_text("token")\n'
                '    Ok(text): console.print(text)\n'
                '    Error(_): console.print("missing")\n'
                '  end\n'
                '  Ok(output.status)\n'
                'end\n'
            )
            tool = folder / "fixture"
            run(binary, ["build", str(fixture), "-o", str(tool), "--root", str(folder),
                         "--asset-dir", str(assets)], 0)
            result = subprocess.run([tool], cwd=isolated, env={"PATH": ""},
                                    capture_output=True, timeout=10)
            assert (result.returncode, result.stdout, result.stderr) == (
                0, b"child ok\nembedded\n", b""), result

        program = folder / "main.mo"
        program.write_text(
            'module Main\n\n'
            'fn choose(b: Bool) : Int\n'
            '  if b\n'
            '    10\n'
            '  else\n'
            '    20\n'
            '  end\n'
            'end\n\n'
            'fn holds(i: Int) : Int\n'
            '  promise "returns its input"\n'
            '    result == i\n'
            '  end\n'
            '  i\n'
            'end\n\n'
            'test "true branch"\n'
            '  assert choose(true) == 10\n'
            'end\n\n'
            'test "false branch"\n'
            '  assert choose(false) == 20\n'
            'end\n'
        )
        report = folder / "coverage.lcov"

        def totals(args):
            result = run(binary, ["test", str(program), "--coverage", "--json", "--lcov",
                                  str(report), *args], 0)
            records = [json.loads(line) for line in result.stdout.splitlines()]
            assert len([record for record in records if record["record"] == "coverage-file"]) == 1
            return next(record for record in records if record["record"] == "coverage-total")

        first = totals(["--only", "Main.test.1"])
        full = totals(["--jobs", "2"])
        assert first["lines"]["covered"] < full["lines"]["covered"]
        assert first["branches"]["covered"] < full["branches"]["covered"]
        assert first["promise_functions"]["covered"] == 0
        assert full["promise_functions"]["covered"] == 1
        assert f"SF:{program}" in report.read_text()
        assert "BRDA:" in report.read_text()
        assert "DA:" in report.read_text()
