#!/usr/bin/env python3
"""Replay recorded actor code across library changes and refuse unreplayable history."""
import hashlib
import pathlib
import sqlite3
import sys
import tempfile
from check_upgrades import OLD, NEW, run, serve


def recorded_tests(binary, root, *, migrate=False, handler=False):
    lib, data = root / "lib", root / "data"
    lib.mkdir()
    data.mkdir()
    worker = lib / "worker.mo"
    worker.write_text("module Worker\nexpose shutdown\nfn shutdown() : Unit\n  Unit\nend\n")
    source = root / "main.mo"
    old = OLD.replace("module Main", "module Main\nuse Worker").replace(
        "_now: Time) : Int", "_now: Time) : (State, Int)").replace(
        "  state.old_field\n", "  (State(old_field: state.old_field + 1), state.old_field)\n")
    old += 'test "shutdown"\n  Worker.shutdown()\n  assert true\nend\n'
    if handler:
        old = old.replace("  (State(", "  Worker.shutdown()\n  (State(")
    source.write_text(old)
    serve(binary, source, data, 7, "--lib", lib)
    database = data / "service.sqlite"
    with sqlite3.connect(database) as con:
        assert con.execute("select count(*) from log").fetchone() == (1,)
        before = list(con.iterdump())

    worker.write_text("module Worker\nexpose shutdown\nfn shutdown() : Bool\n  true\nend\n")
    flags = ["--lib", lib]
    stale = run(binary, "check", source, *flags)
    assert stale.returncode == 1 and b"E0056" in stale.stderr, stale
    restart = run(binary, "serve", "--data", data, "--port", "0", *flags)
    assert restart.returncode == 1 and b"E1429" in restart.stderr, restart

    candidate = NEW if migrate else OLD
    if migrate:
        flags.extend(["--migrate", "migrate"])
    upgrade = ["serve", source, "--data", data, "--port", "0", "--upgrade", *flags]
    if handler:
        source.write_text(candidate)
        blocked = run(binary, *upgrade)
        assert blocked.returncode == 1 and b"E1429" in blocked.stderr, blocked
        assert b"E0056" in blocked.stderr, blocked
        with sqlite3.connect(database) as con:
            assert list(con.iterdump()) == before
        return
    source.write_text(candidate + 'test "invalid"\n  42\n  assert true\nend\n')
    invalid = run(binary, *upgrade)
    assert invalid.returncode == 1 and b"E0056" in invalid.stderr, invalid
    source.write_text(candidate + 'test "failing"\n  assert false\nend\n')
    failed = run(binary, *upgrade)
    assert failed.returncode == 1 and b"E1433" in failed.stderr, failed
    source.write_text(candidate)
    checked = run(binary, "check", source, "--upgrade-from", data, *flags)
    assert checked.returncode == 0, checked
    with sqlite3.connect(database) as con:
        assert list(con.iterdump()) == before
    expected = 18 if migrate else 8
    serve(binary, source, data, expected, "--upgrade", *flags)
    serve(binary, None, data, expected, "--lib", lib)


def main():
    binary = pathlib.Path(sys.argv[1]).resolve()
    for options in ({}, {"migrate": True}, {"handler": True}):
        with tempfile.TemporaryDirectory(prefix="mo-upgrade-tests-") as tmp:
            recorded_tests(binary, pathlib.Path(tmp), **options)
    for schema_only, tail in [(False, False), (True, False), (False, True)]:
        with tempfile.TemporaryDirectory(prefix="mo-upgrade-fallback-") as tmp:
            root = pathlib.Path(tmp)
            data = root / "data"
            data.mkdir()
            source = root / "main.mo"
            old = OLD
            if tail:
                old = old.replace("_now: Time) : Int", "_now: Time) : (State, Int)").replace(
                    "  state.old_field\n", "  (state, state.old_field)\n")
            source.write_text(old)
            serve(binary, source, data, 7)
            with sqlite3.connect(data / "service.sqlite") as con:
                bundle, context = con.execute("select bundle, context from program").fetchone()
                broken = bundle.replace(b"state.old_field", b"state.bad_field")
                assert broken != bundle
                # Simulate a later compiler rejecting a previously valid body.
                con.execute("update program set bundle=?,source=?",
                            (broken, hashlib.sha256(broken).digest()))
                if schema_only:
                    start = context.index(b"MOCS\1")
                    broken_context = context[:start] + context[start:].replace(
                        b"old_field: Int", b"bad_field: Int")
                    assert broken_context != context
                    con.execute("update program set context=?,context_digest=?",
                                (broken_context, hashlib.sha256(broken_context).digest()))
                con.commit()
                before = list(con.iterdump())
                log_count = con.execute("select count(*) from log").fetchone()[0]
                assert bool(log_count) == tail
            refusal = run(binary, "serve", "--data", data, "--port", "0")
            assert refusal.returncode == 1 and b"E1429" in refusal.stderr, refusal
            source.write_text(NEW)
            if tail:
                result = run(binary, "serve", source, "--data", data, "--port", "0",
                             "--upgrade", "--migrate", "migrate")
                assert result.returncode == 1 and b"E1429" in result.stderr, result
                with sqlite3.connect(data / "service.sqlite") as con:
                    assert list(con.iterdump()) == before
            else:
                serve(binary, source, data, 17, "--upgrade", "--migrate", "migrate")
                serve(binary, None, data, 17)
    print("upgrade fallback: pass")


if __name__ == "__main__":
    main()
