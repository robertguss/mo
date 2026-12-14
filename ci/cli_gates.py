import base64
import concurrent.futures
import hashlib
import json
import os
import pathlib
import socket
import struct
import subprocess
import sys
import tempfile
import time

from cli_common import records, root, run

GATES = "tests/cli/gates"
SURVIVOR = "tests/errors/e1439/main.mo"


def bundle(folder, entry, files):
    def field(data):
        return struct.pack("<I", len(data)) + data
    wire = b"MOSB\1" + field(entry.encode()) + struct.pack("<I", len(files))
    for name in sorted(files):
        wire += field(name.encode()) + field((folder / name).read_bytes())
    return wire


def totals(binary, path, status):
    items = records(run(binary, ["test", "--mutants", "--json", path], status), "test")
    return items, items[-1]


def check_mutants(total, tried, survived=0, dropped=0, **killed):
    kinds = {"promise": 0, "example": 0, "test": 0, "recovery": 0, "start": 0, **killed}
    assert total["mutants"] == {"tried": tried, "killed": kinds, "survived": survived,
                                "dropped": dropped}, total
    assert sum(kinds.values()) + survived == tried, total


def mutants(binary):
    # Plain `mo test` runs checks only and emits no mutant pass or E1439/E1440 diagnostics.
    plain = run(binary, ["test", SURVIVOR], 0)
    assert not plain.stderr and b"mutants:" not in plain.stdout and b"gates:" not in plain.stdout
    plain_json = records(run(binary, ["test", "--json", SURVIVOR], 0), "test")[-1]
    assert "mutants" not in plain_json and "gates" not in plain_json, plain_json

    items, total = totals(binary, SURVIVOR, 1)
    survivors = [r for r in items if r["record"] == "diagnostic"]
    assert [(r["code"], r["primary"]["line"], r["primary"]["label"]) for r in survivors] == [
        ("E1439", 9, "Main.small: boundary, `<` to `<=`")], survivors
    check_mutants(total, 2, survived=1, test=1)
    again, _ = totals(binary, SURVIVOR, 1)
    for listed in (items, again):
        for r in listed:
            r.pop("microseconds", None)
    assert json.dumps(items) == json.dumps(again)

    refused = (b"--mutants runs every check and tries every mutant; it takes no "
               b"--only, --in, --calls, --seconds, --max-stack, --max-depth, --max-heap, "
               b"--bundle or --strength: \"--mutants\"\n")
    for args in (["--only", "Main.test.1"], ["--in", "Main"], ["--calls", "10"],
                 ["--seconds", "5"], ["--max-depth", "100"], ["--bundle"], ["--strength", "x"]):
        assert run(binary, ["test", "--mutants", *args, SURVIVOR], 2).stderr == refused, args
    assert run(binary, ["test", "--mutants", "-o", "a.bc", SURVIVOR], 2).stderr == (
        b'flag is not accepted by this command: "-o"\n')
    assert run(binary, ["test", "--gates", SURVIVOR], 2).stderr == b'unknown flag: "--gates"\n'
    assert run(binary, ["test", "--against", SURVIVOR, SURVIVOR], 2).stderr == (
        b'unknown flag: "--against"\n')
    strength = run(binary, ["test", SURVIVOR, "--strength", "tests/cli/strength/versions"], 0)
    assert b"mutants" not in strength.stdout and not strength.stderr, strength
    with tempfile.TemporaryDirectory() as scratch:
        survivor = pathlib.Path(scratch) / "survivor.mosb"
        survivor.write_bytes(bundle(root / "tests/errors/e1439", "main.mo", ["main.mo"]))
        door = run(binary, ["test", "--bundle", survivor], 0)
    assert b"mutants" not in door.stdout and not door.stderr, door

    items, total = totals(binary, f"{GATES}/killed/main.mo", 0)
    check_mutants(total, 3, promise=1, example=1, test=1)
    assert [(r["function"], r["kind"], r["outcome"], r["by"], r["check"]) for r in items
            if r["record"] == "mutant"] == [
        ("Main.both", "logic", "killed", "promise", "Main.both.promise.1"),
        ("Main.add", "arithmetic", "killed", "example", "Main.add.example.1"),
        ("Main.flip", "not", "killed", "test", "Main.test.1")], items

    items, total = totals(binary, f"{GATES}/unrun/main.mo", 1)
    assert [r["primary"]["label"] for r in items if r["record"] == "diagnostic"] == [
        "Main.neither: not, `not` removed; no check runs this function",
        "Main.neither: logic, `or` to `and`; no check runs this function",
        "Main.head: int, `0` to `1`; no check runs this function"], items
    check_mutants(total, 3, survived=3, dropped=1)
    assert [(r["line"], r["column"], r["original"], r["replacement"], r["outcome"]) for r in items
            if r["record"] == "mutant"] == [
        (4, 3, "not", "", "survived"), (4, 10, "or", "and", "survived"),
        (8, 12, "or", "and", "dropped"), (8, 15, "0", "1", "survived")], items
    plain_list = run(binary, ["test", "--list", f"{GATES}/unrun/main.mo"], 0)
    assert plain_list.stdout == b"Main.test.1\n", plain_list.stdout
    listing = run(binary, ["test", "--mutants", "--list", f"{GATES}/unrun/main.mo"], 0)
    assert listing.stdout.decode().splitlines() == [
        "Main.test.1",
        f"mutant {GATES}/unrun/main.mo:4:3 Main.neither: not, `not` removed",
        f"mutant {GATES}/unrun/main.mo:4:10 Main.neither: logic, `or` to `and`",
        f"mutant {GATES}/unrun/main.mo:8:12 Main.head: logic, `or` to `and`",
        f"mutant {GATES}/unrun/main.mo:8:15 Main.head: int, `0` to `1`",
        "function Main.neither: 2 mutants", "function Main.head: 2 mutants",
        "function Main.main: 0 mutants"], listing.stdout
    listed = records(run(binary, ["test", "--mutants", "--list", "--json",
                                  f"{GATES}/unrun/main.mo"], 0), "test")
    assert [r for r in listed if r["record"] == "mutant"] == [
        {k: v for k, v in r.items() if k not in ("outcome", "by", "check")} for r in items
        if r["record"] == "mutant"], listed
    assert [(r["name"], r["mutants"]) for r in listed if r["record"] == "function"] == [
        ("Main.neither", 2), ("Main.head", 2), ("Main.main", 0)], listed

    failing = run(binary, ["test", "--mutants", f"{GATES}/failing/main.mo"], 1)
    lines = failing.stdout.splitlines(keepends=True)
    assert b"  input n = 100\n" in lines, failing.stdout
    assert lines[-2] == b"mutants: did not run: a check did not pass\n" and not failing.stderr, lines
    failing_json = records(run(binary, ["test", "--mutants", "--json",
                                        f"{GATES}/failing/main.mo"], 1), "test")[-1]
    assert failing_json["mutants"] is None, failing_json

    _, total = totals(binary, f"{GATES}/loops/main.mo", 0)
    check_mutants(total, 4, example=4)
    _, total = totals(binary, f"{GATES}/divide/main.mo", 0)
    check_mutants(total, 2, example=2)
    _, total = totals(binary, f"{GATES}/dropped/main.mo", 0)
    check_mutants(total, 0, dropped=1)
    _, total = totals(binary, f"{GATES}/anchors/main.mo", 0)
    check_mutants(total, 4, promise=1, start=3)
    _, total = totals(binary, f"{GATES}/empty/main.mo", 0)
    check_mutants(total, 0)

    # Exposed functions and service tools without examples/promises pass both `mo test` and
    # `mo test --mutants` whenever tests exercise their code (no E1440 gate).
    with tempfile.TemporaryDirectory(prefix="mo-mutants-exposed-") as scratch:
        path = pathlib.Path(scratch) / "main.mo"
        path.write_text(
            "module Main\nexpose owner, add\n\n"
            "struct Account\n  owner: Text\nend\n\n"
            "fn owner(a: Account) : Text\n  a.owner\nend\n\n"
            "fn add(a: Int, b: Int) : Int\n  a + b\nend\n\n"
            "test \"exercised by test\"\n"
            "  assert owner(Account(owner: \"alice\")) == \"alice\"\n"
            "  assert add(2, 3) == 5\n"
            "end\n")
        assert run(binary, ["test", str(path)], 0).stderr == b""
        _, total = totals(binary, str(path), 0)
        check_mutants(total, 1, test=1)

    library = subprocess.run([str(binary), "test", "--mutants", "--json", "lib/list.mo"], cwd=root,
                             capture_output=True, timeout=300)
    items = records(library, "test")
    total = items[-1]
    killed = sum(total["mutants"]["killed"].values())
    assert library.returncode == 0 and killed > 0 and total["mutants"]["survived"] == 0, total
    assert not [r for r in items if r["record"] == "diagnostic"], items
    assert total["mutants"]["dropped"] == 0 and total["errors"] == 0, total


def file_tree_confinement(binary):
    with tempfile.TemporaryDirectory() as folder:
        directory = pathlib.Path(folder)
        capability = directory / "root"
        subtree = capability / "box"
        nested = subtree / "nested"
        nested.mkdir(parents=True)
        external = directory / "external"
        external.mkdir()
        sentinel = external / "keep"
        sentinel.write_bytes(b"outside")
        (nested / "link").symlink_to(external, target_is_directory=True)
        (nested / "file").write_bytes(b"local")
        source = directory / "main.mo"
        source.write_text(
            'module Main\n'
            'fn main(files: Files, console: Console) : Result(Unit, FileError)\n'
            '  boxed = files.within("box")\n'
            '  info = try boxed.read_only.stat("nested/link")\n'
            '  if info.kind != "link"\n'
            '    stop "stat followed the link"\n'
            '  end\n'
            '  try boxed.remove_all("nested")\n'
            '  if boxed.exists?("nested")\n'
            '    stop "subtree remains"\n'
            '  end\n'
            '  if boxed.remove_all(".").ok?\n'
            '    stop "could remove the capability root"\n'
            '  end\n'
            '  if boxed.temp_folder("../escape").ok?\n'
            '    stop "accepted escaping prefix"\n'
            '  end\n'
            '  temporary = try boxed.temp_folder("test")\n'
            '  console.print(temporary)\n'
            '  Ok(Unit)\n'
            'end\n',
        )
        result = run(binary, ["run", "--root", str(capability), str(source)], 0)
        name = result.stdout.decode().strip()
        assert name.startswith("test-") and "/" not in name, name
        assert (subtree / name).stat().st_mode & 0o777 == 0o700
        assert not (capability / name).exists()
        assert sentinel.read_bytes() == b"outside"
        assert not nested.exists()


def binary_console_and_env_trace(binary):
    with tempfile.TemporaryDirectory() as folder:
        directory = pathlib.Path(folder)
        source = directory / "main.mo"
        trace = directory / "io.motrace"
        source.write_text(
            'module Main\n'
            'fn main(console: Console, env: Env) : Int\n'
            '  lead = console.read_line or ""\n'
            '  payload = console.read_bytes(4)\n'
            '  values = env.to_map\n'
            '  console.write(lead)\n'
            '  console.write_bytes(payload)\n'
            '  console.write_error("err")\n'
            '  console.flush\n'
            '  if values.get("MO_EXAMPLE_MODE") == Some("demo") and not console.isatty?: 0 else: 1\n'
            'end\n',
        )
        env = {"MO_EXAMPLE_MODE": "demo", "MO_TEST_SECRET": "private-canary-7298"}
        if "LLVM_PROFILE_FILE" in os.environ:
            env["LLVM_PROFILE_FILE"] = os.environ["LLVM_PROFILE_FILE"]
        record = subprocess.run(
            [str(binary), "run", "--record", str(trace), str(source)],
            input=b"header\r\n\x00\x80\xff\n",
            capture_output=True,
            timeout=5,
            env=env,
        )
        assert (record.returncode, record.stdout, record.stderr) == (0, b"header\x00\x80\xff\n", b"err"), record
        raw = trace.read_bytes()
        assert b"private-canary-7298" not in raw and b"<REDACTED>" in raw
        replay = run(binary, ["replay", str(trace)], 0)
        assert b"diverged" not in replay.stderr, replay
        run(binary, ["replay", "--to-test", "-o", str(source), str(trace)], 0)
        generated = source.read_bytes()
        assert b"private-canary-7298" not in generated
        assert b'MO_EXAMPLE_MODE' in generated and b'<REDACTED>' in generated


def command_binary_stdin(binary):
    if not sys.platform.startswith("linux"):
        return
    with tempfile.TemporaryDirectory() as folder:
        directory = pathlib.Path(folder)
        source = directory / "main.mo"
        (directory / "work").mkdir()
        (directory / "readable").mkdir()
        (directory / "readable" / "token").write_bytes(b"ok")
        source.write_text(
            'module Main\n'
            'use Command\n'
            'fn main(command: Command, read: ReadFiles) : Result(Int, Command.CommandError)\n'
            '  forall_env = command.with_env({"LD_PRELOAD": "blocked"})\n'
            '  if forall_env.ok?\n'
            '    stop "accepted loader environment"\n'
            '  end\n'
            '  if command.allow_workspace_paths(["../outside"]).ok?\n'
            '    stop "accepted outside workspace"\n'
            '  end\n'
            '  selected = try command.within("work").allow_read_path(read, "readable")\n'
            '  configured = try selected.with_env({"MODE": "stdio"})\n'
            '  prepared = Command.spec("sh", ["-c", "printf $MODE; cat ../readable/token; printf %131072s \'\'; printf %131072s \'\' >&2; cat"]).with_stdin("x".repeat(131072).bytes)\n'
            '  result = try prepared.run_spec(configured, 3.seconds)\n'
            '  if result.status != 0 or result.stdout.byte_count != 262151 or result.stderr.byte_count != 131072\n'
            '    stop "duplex input/output did not complete"\n'
            '  end\n'
            '  if not result.stdout.starts_with?("stdiook") or not result.stdout.ends_with?("xxx")\n'
            '    stop "did not use explicit env, read path, or input"\n'
            '  end\n'
            '  proc = try Command.spec("cat", []).with_stdin("a".bytes).spawn_spec(configured)\n'
            '  count = try proc.write_stdin("b".bytes, 1.second)\n'
            '  try proc.close_stdin\n'
            '  tail = try proc.wait(2.seconds)\n'
            '  Ok(if count == 1 and tail.stdout == "ab": 0 else: 1)\n'
            'end\n',
        )
        run(binary, ["run", "--root", str(directory), str(source)], 0)


def outbound_stream_confinement(binary):
    with socket.socket() as listener, tempfile.TemporaryDirectory() as folder:
        directory = pathlib.Path(folder)
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        listener.settimeout(5)
        port = listener.getsockname()[1]
        source = directory / "main.mo"
        source.write_text(
            'module Main\n'
            'use Http\n'
            'fn main(network: Network) : Result(Int, Http.HttpError)\n'
            '  local = network.allow_hosts(["127.0.0.1"])\n'
            f'  request = Http.get("http://127.0.0.1:{port}/").keep_alive\n'
            '  first = try request.send(local)\n'
            '  streamed = request.within(150.milliseconds).total_timeout(None).idle_timeout(700.milliseconds)\n'
            '  stream = try streamed.open_stream(local)\n'
            '  second = try stream.collect\n'
            '  Ok(if first.text == Some("once") and second.text == Some("twice"): 0 else: 1)\n'
            'end\n',
        )

        def peer():
            with listener.accept()[0] as stream, stream.makefile("rb") as request:
                stream.settimeout(4)
                for body, delay in ((b"once", False), (b"twice", True)):
                    head = request.readline()
                    assert head == b"GET / HTTP/1.1\r\n", head
                    while request.readline() not in (b"", b"\r\n"):
                        pass
                    stream.sendall(f"HTTP/1.1 200 OK\r\nContent-Length: {len(body)}\r\n\r\n".encode())
                    if delay:
                        time.sleep(0.3)
                    stream.sendall(body)

        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as executor:
            worker = executor.submit(peer)
            result = subprocess.run([str(binary), "run", str(source)], capture_output=True, timeout=6)
            assert result.returncode == 0, result.stderr
            worker.result(timeout=5)

    if not sys.platform.startswith("linux"):
        return
    with (tempfile.TemporaryDirectory() as folder, socket.socket(socket.AF_UNIX) as listener,
          socket.socket(socket.AF_UNIX) as outside_listener):
        directory = pathlib.Path(folder)
        workspace = directory / "workspace"
        workspace.mkdir()
        sock = workspace / "service.sock"
        listener.bind(str(sock))
        listener.listen()
        listener.settimeout(5)
        outside = directory / "outside.sock"
        outside_listener.bind(str(outside))
        outside_listener.listen()
        (workspace / "escape.sock").symlink_to(outside)
        source = directory / "main.mo"
        source.write_text(
            'module Main\n'
            'fn main(network: Network, files: Files) : Result(Int, NetworkError)\n'
            '  connection = try network.connect_unix(files, "service.sock", 1.second)\n'
            '  try connection.send("ping".bytes)\n'
            '  response = try connection.receive(4)\n'
            '  refused = network.connect_unix(files, "escape.sock", 1.second)\n'
            '  Ok(if response == "pong".bytes and refused.error?: 0 else: 1)\n'
            'end\n',
        )

        def unix_peer():
            with listener.accept()[0] as stream:
                stream.settimeout(4)
                assert stream.recv(4) == b"ping"
                stream.sendall(b"pong")

        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as executor:
            worker = executor.submit(unix_peer)
            result = subprocess.run(
                [str(binary), "run", "--root", str(workspace), str(source)],
                capture_output=True,
                timeout=6,
            )
            assert result.returncode == 0, result.stderr
            worker.result(timeout=5)


def outbound_websocket(binary):
    with socket.socket() as listener, tempfile.TemporaryDirectory() as folder:
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        listener.settimeout(5)
        port = listener.getsockname()[1]
        source = pathlib.Path(folder) / "main.mo"
        source.write_text(
            'module Main\n'
            'use Websocket\n'
            'fn main(net: Network) : Result(Int, Websocket.WebSocketError)\n'
            '  local = net.allow_hosts(["127.0.0.1"])\n'
            f'  socket = try Websocket.with_headers(local, "ws://127.0.0.1:{port}/chat", [("Authorization", "Bearer fixture")], 2.seconds)\n'
            '  (message, next) = try socket.next\n'
            '  try next.send_bytes(Bytes.from_list([0, 255]))\n'
            '  Ok(if message == Websocket.TextMessage(body: "hi"): 0 else: 1)\n'
            'end\n',
        )

        def websocket_peer():
            with listener.accept()[0] as stream, stream.makefile("rb") as request:
                stream.settimeout(4)
                assert request.readline() == b"GET /chat HTTP/1.1\r\n"
                headers = {}
                for line in request:
                    if line == b"\r\n":
                        break
                    name, value = line.split(b":", 1)
                    headers[name.lower()] = value.strip()
                assert headers[b"authorization"] == b"Bearer fixture"
                nonce = headers[b"sec-websocket-key"]
                assert len(base64.b64decode(nonce, validate=True)) == 16
                assert nonce != b"dGhlIHNhbXBsZSBub25jZQ=="
                accepted = base64.b64encode(hashlib.sha1(nonce + b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11").digest())
                stream.sendall(
                    b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n"
                    b"Connection: Upgrade\r\nSec-WebSocket-Accept: " + accepted + b"\r\n\r\n\x81\x02hi"
                )
                wire = request.read(8)
                assert wire[:2] == b"\x82\x82", wire
                assert bytes(value ^ key for value, key in zip(wire[6:], wire[2:6])) == b"\x00\xff"

        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as executor:
            peer = executor.submit(websocket_peer)
            result = subprocess.run([str(binary), "run", str(source)], capture_output=True, timeout=6)
            assert result.returncode == 0, result.stderr
            peer.result(timeout=5)


def structured_tasks(binary):
    with tempfile.TemporaryDirectory() as folder:
        directory = pathlib.Path(folder)
        one = directory / "one"
        two = directory / "two"
        one.mkdir()
        two.mkdir()
        src = one / "main.mo"
        src.write_text(
            'module Main\n'
            'use Task\n'
            'seed = 40 + 2\n'
            'fn main(processes: Processes, clock: Clock, console: Console) : Int\n'
            '  (a, b) = Task.both(processes, fn()\n'
            '    clock.sleep(400.milliseconds)\n'
            '    seed\n'
            '  end, fn()\n'
            '    clock.sleep(400.milliseconds)\n'
            '    seed + 1\n'
            '  end)\n'
            '  winner = Task.race(processes, [fn()\n'
            '    clock.sleep(3.seconds)\n'
            '    1\n'
            '  end, fn()\n'
            '    clock.sleep(25.milliseconds)\n'
            '    2\n'
            '  end])\n'
            '  console.print("#{a},#{b},#{winner or 0}")\n'
            '  if (a, b, winner) == (42, 43, Some(2)): 0 else: 1\n'
            'end\n',
        )
        trace = one / "tasks.motrace"
        started = time.monotonic()
        result = run(binary, ["run", "--record", str(trace), str(src)], 0, timeout=8)
        elapsed = time.monotonic() - started
        assert elapsed < 2.5, elapsed
        assert result.stdout == b"42,43,2\n", result
        replay = run(binary, ["replay", "--json", str(trace)], 0)
        assert b'"verdict":"reproduced"' in replay.stdout, replay
        assert run(binary, ["replay", "--json", str(trace)], 0).stdout == replay.stdout
        rewound = run(binary, ["rewind", "--json", "--back", "5", str(trace)], 0)
        assert run(binary, ["rewind", "--json", "--back", "5", str(trace)], 0).stdout == rewound.stdout

        failed = one / "failed.motrace"
        src.write_text(
            'module Main\n'
            'use Task\n'
            'fn main(processes: Processes, clock: Clock) : Int\n'
            '  results = Task.all(processes, [fn()\n'
            '    clock.sleep(10.seconds)\n'
            '    5\n'
            '  end, fn()\n'
            '    if clock.monotonic >= 0.seconds\n'
            '      stop "branch stopped"\n'
            '    end\n'
            '    7\n'
            '  end])\n'
            '  results.first or 1\n'
            'end\n',
        )
        started = time.monotonic()
        failure = run(binary, ["run", "--record", str(failed), str(src)], 70, timeout=5)
        assert time.monotonic() - started < 3, failure.stderr
        assert b"branch stopped" in failure.stderr, failure.stderr
        assert b'"verdict":"reproduced"' in run(binary, ["replay", "--json", str(failed)], 0).stdout

        src.write_text(
            'module Main\n'
            'use Task\n'
            'fn main(processes: Processes, clock: Clock) : Int\n'
            '  results = Task.all(processes, [fn() allocate(clock) end, fn() allocate(clock) end])\n'
            '  if results == [200000, 200000]: 0 else: 1\n'
            'end\n'
            'fn allocate(clock: Clock) : Int\n'
            '  bytes = Bytes.zeroed(200000)\n'
            '  clock.sleep(200.milliseconds)\n'
            '  bytes.size\n'
            'end\n',
        )
        run(binary, ["run", "--max-heap", "1048576", str(src)], 0)
        limited = run(binary, ["run", "--max-heap", "150000", str(src)], 70)
        assert b"--max-heap" in limited.stderr, limited.stderr

        invalid = two / "main.mo"
        for capability in ("Connection", "Sqlite.Database", "Files.File", "Command.Process",
                           "Random"):
            addon = capability.split(".")[0]
            imports = f"use {addon}\n" if addon == "Command" else ""
            invalid.write_text(
                'module Main\n'
                'use Task\n'
                f'{imports}'
                f'fn read_one(processes: Processes, handle: {capability}) : List(Int)\n'
                '  Task.all(processes, [fn() borrow(handle) end])\n'
                'end\n'
                f'fn borrow(handle: {capability}) : Int\n'
                '  1\n'
                'end\n',
            )
            check = run(binary, ["check", str(invalid)], 1)
            assert b"E0091" in check.stderr, (capability, check.stderr)

    with socket.socket() as listener, tempfile.TemporaryDirectory() as folder:
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        listener.settimeout(5)
        port = listener.getsockname()[1]
        source = pathlib.Path(folder) / "main.mo"
        source.write_text(
            'module Main\n'
            'use Task\n'
            'fn main(processes: Processes, net: Network) : Int\n'
            '  local = net.allow_hosts(["127.0.0.1"])\n'
            '  values = Task.both(processes, fn() one(local) end, fn() one(local) end)\n'
            '  if values == (13, 13): 0 else: 1\n'
            'end\n'
            'fn one(net: Network) : Int\n'
            f'  case net.connect("127.0.0.1", {port}, 2.seconds)\n'
            '    Error(_): 0\n'
            '    Ok(connection):\n'
            '      case connection.receive(1)\n'
            '        Ok(_): 13\n'
            '        Error(_): 0\n'
            '      end\n'
            '  end\n'
            'end\n',
        )

        def wait_for_both():
            with listener.accept()[0] as first, listener.accept()[0] as second:
                first.sendall(b"x")
                second.sendall(b"x")

        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as executor:
            peer = executor.submit(wait_for_both)
            result = run(binary, ["run", str(source)], 0, timeout=6)
            assert not result.stderr
            peer.result(timeout=5)
