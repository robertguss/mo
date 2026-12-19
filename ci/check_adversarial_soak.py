#!/usr/bin/env python3
"""Adversarial hybrid-upgrade soak harness for Mo Phase 5.0/5.1/5.3 hardening.

Exercises concurrently against a live multi-actor hybrid `mo serve`:
- Legitimate HTTP, durable-actor writes, and WebSocket echo across N valid `mo push` upgrades
- Slowloris incomplete-header TCP connections
- WebSocket >1,024-fragment 0-byte continuation flood (asserts Close 1009)
- HTTP chunked >1,024-chunk flood and oversized declared chunk header (asserts 400/413)
- Admin-socket MCP torture: >64 session LRU eviction, DELETE /mcp 204+404, 4 SSE + 5th 503,
  and non-blocking POST /mcp + live `mo push` while SSE streams stay open
- Rejected bad-global-init `mo push` followed by valid live upgrades
- Bounded RSS/FD tracking and prompt SIGTERM shutdown (<5s) with live SSE streams open
"""

import argparse
import base64
import hashlib
import http.client
import json
import os
import pathlib
import socket
import struct
import subprocess
import tempfile
import threading
import time


AUDIT_MOD_SOURCE = '''module AuditLogMod
expose AuditLog

durable actor AuditLog
  state Int = 0
  calls mark, count
end

fn mark(s: Int, _at: Time) : (Int, Int)
  n = s + 1
  (n, n)
end

fn count(s: Int, _at: Time) : Int
  s
end
'''


def build_app_source(version: str, bad_init: bool = False) -> str:
    bad_block = ""
    if bad_init:
        bad_block = """
fn bad_spin(n: Int) : Int
  bad_spin(n + 1)
end

BAD_GLOBAL = bad_spin(0)
"""
    return f'''module Main
use AuditLogMod
use HttpServer
use Web

durable actor Counter
  state Int = 0
  calls inc, get
end

fn inc(s: Int, _at: Time) : (Int, Int)
  n = s + 1
  (n, n)
end

fn get(s: Int, _at: Time) : Int
  s
end
{bad_block}
struct Ctx
  counter: Counter
  audit: AuditLogMod.AuditLog
end

fn handle_health(_ctx: Ctx, _wctx: Web.Context) : HttpServer.Response
  HttpServer.text(200, "{{\\"version\\":\\"{version}\\"}}")
end

fn handle_inc(ctx: Ctx, _wctx: Web.Context) : HttpServer.Response
  n = ctx.counter.inc
  _ = ctx.audit.mark
  HttpServer.text(200, "{{\\"version\\":\\"{version}\\",\\"count\\":#{{n}}}}")
end

fn handle_stats(ctx: Ctx, _wctx: Web.Context) : HttpServer.Response
  c = ctx.counter.get
  a = ctx.audit.count
  HttpServer.text(200, "{{\\"version\\":\\"{version}\\",\\"count\\":#{{c}},\\"audit\\":#{{a}}}}")
end

fn handle_echo(_ctx: Ctx, wctx: Web.Context) : HttpServer.Response
  HttpServer.text(200, "len:#{{wctx.request.body.size}}")
end

fn handle_ws(_ctx: Ctx, _wctx: Web.Context, sock: HttpServer.WebSocket) : Unit
  case sock.receive(5.seconds)
    Ok(HttpServer.WsText(msg)):
      case sock.send_text("{version}:#{{msg}}")
        Ok(_): Unit
        Error(_): Unit
      end
    Ok(_) | Error(_): Unit
  end
  case sock.close(1000, "done")
    Ok(_): Unit
    Error(_): Unit
  end
end

fn build_router() : Web.Router(Ctx)
  Web.new[Ctx]().get("/health", handle_health).post("/inc", handle_inc).get(
    "/stats",
    handle_stats
  ).post("/echo", handle_echo).ws("/ws", handle_ws)
end

fn main(
  http: HttpServer,
  procs: Processes,
  env: Env,
  counter: Counter,
  audit: AuditLogMod.AuditLog
)
  host = env.get("MO_BIND") or "127.0.0.1"
  port = (env.get("MO_PORT") or "0").to_int or 0
  cfg = HttpServer.config(host, port)
  listener = case HttpServer.listen(http, cfg)
    Ok(l): l
    Error(e): stop "listen failed: #{{e}}"
  end
  ctx = Ctx(counter: counter, audit: audit)
  case Web.serve(build_router(), ctx, listener, procs)
    Ok(_): Unit
    Error(_): Unit
  end
end
'''


def http_req(
    port: int,
    method: str,
    path: str,
    body: bytes | None = None,
    timeout: float = 5.0,
) -> tuple[int, bytes]:
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=timeout)
    try:
        conn.request(method, path, body=body)
        resp = conn.getresponse()
        return resp.status, resp.read()
    finally:
        conn.close()


def masked_ws_frame(opcode: int, payload: bytes, fin: bool = True) -> bytes:
    mask = b"\x37\xfa\x21\x3d"
    first = (0x80 if fin else 0x00) | (opcode & 0x0F)
    header = bytearray([first])
    n = len(payload)
    if n < 126:
        header.append(0x80 | n)
    elif n < 65536:
        header.append(0x80 | 126)
        header.extend(struct.pack("!H", n))
    else:
        header.append(0x80 | 127)
        header.extend(struct.pack("!Q", n))
    header.extend(mask)
    masked = bytes(b ^ mask[i % 4] for i, b in enumerate(payload))
    return bytes(header) + masked


def recv_exact(sock: socket.socket, n: int) -> bytes:
    buf = bytearray()
    while len(buf) < n:
        chunk = sock.recv(n - len(buf))
        if not chunk:
            raise EOFError("unexpected EOF")
        buf.extend(chunk)
    return bytes(buf)


def read_ws_frame(sock: socket.socket) -> tuple[int, bytes]:
    b0, b1 = recv_exact(sock, 2)
    opcode = b0 & 0x0F
    length = b1 & 0x7F
    if length == 126:
        length = struct.unpack("!H", recv_exact(sock, 2))[0]
    elif length == 127:
        length = struct.unpack("!Q", recv_exact(sock, 8))[0]
    return opcode, recv_exact(sock, length)


def ws_connect(port: int, timeout: float = 5.0) -> socket.socket:
    sock = socket.create_connection(("127.0.0.1", port), timeout=timeout)
    sock.settimeout(timeout)
    key = base64.b64encode(os.urandom(16)).decode("ascii")
    expected = base64.b64encode(
        hashlib.sha1((key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode()).digest()
    ).decode("ascii")
    req = (
        f"GET /ws HTTP/1.1\r\n"
        f"Host: 127.0.0.1:{port}\r\n"
        f"Upgrade: websocket\r\n"
        f"Connection: Upgrade\r\n"
        f"Sec-WebSocket-Version: 13\r\n"
        f"Sec-WebSocket-Key: {key}\r\n\r\n"
    ).encode("ascii")
    sock.sendall(req)
    head = bytearray()
    while not head.endswith(b"\r\n\r\n"):
        head.extend(recv_exact(sock, 1))
    head_text = head.decode("ascii")
    if not head_text.startswith("HTTP/1.1 101 ") or expected not in head_text:
        sock.close()
        raise RuntimeError(f"WS handshake failed: {head_text!r}")
    return sock


def ws_echo(port: int, msg: str, timeout: float = 5.0) -> str:
    sock = ws_connect(port, timeout=timeout)
    try:
        sock.sendall(masked_ws_frame(0x1, msg.encode("utf-8"), fin=True))
        op, payload = read_ws_frame(sock)
        if op != 0x1:
            raise RuntimeError(f"unexpected WS opcode {op}")
        return payload.decode("utf-8")
    finally:
        sock.close()


def attack_ws_fragment_flood(port: int) -> bool:
    sock = ws_connect(port, timeout=5.0)
    try:
        sock.sendall(masked_ws_frame(0x1, b"", fin=False))
        cont = masked_ws_frame(0x0, b"", fin=False)
        try:
            sock.sendall(cont * 1030)
        except OSError:
            pass
        op, payload = read_ws_frame(sock)
        if op == 0x8 and len(payload) >= 2:
            code = struct.unpack("!H", payload[:2])[0]
            return code == 1009
        return False
    except (EOFError, OSError):
        return False
    finally:
        sock.close()


def attack_http_chunk_flood(port: int) -> int:
    sock = socket.create_connection(("127.0.0.1", port), timeout=5.0)
    sock.settimeout(5.0)
    try:
        head = (
            f"POST /echo HTTP/1.1\r\n"
            f"Host: 127.0.0.1:{port}\r\n"
            f"Transfer-Encoding: chunked\r\n"
            f"Connection: close\r\n\r\n"
        ).encode("ascii")
        chunks = b"1\r\na\r\n" * 1030 + b"0\r\n\r\n"
        try:
            sock.sendall(head + chunks)
        except OSError:
            pass
        resp = b""
        while b"\r\n" not in resp:
            part = sock.recv(4096)
            if not part:
                break
            resp += part
        first = resp.split(b"\r\n", 1)[0].decode("ascii", errors="replace")
        parts = first.split()
        return int(parts[1]) if len(parts) >= 2 and parts[1].isdigit() else 0
    finally:
        sock.close()


def attack_http_oversized_chunk(port: int) -> int:
    sock = socket.create_connection(("127.0.0.1", port), timeout=5.0)
    sock.settimeout(5.0)
    try:
        wire = (
            f"POST /echo HTTP/1.1\r\n"
            f"Host: 127.0.0.1:{port}\r\n"
            f"Transfer-Encoding: chunked\r\n"
            f"Connection: close\r\n\r\n"
            f"2000000\r\n"
        ).encode("ascii")
        sock.sendall(wire)
        resp = b""
        while b"\r\n" not in resp:
            part = sock.recv(4096)
            if not part:
                break
            resp += part
        first = resp.split(b"\r\n", 1)[0].decode("ascii", errors="replace")
        parts = first.split()
        return int(parts[1]) if len(parts) >= 2 and parts[1].isdigit() else 0
    finally:
        sock.close()


def unix_http_request(
    sock_path: pathlib.Path,
    method: str,
    target: str,
    headers: dict[str, str],
    body: bytes = b"",
    timeout: float = 5.0,
) -> tuple[int, dict[str, str], bytes]:
    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    sock.settimeout(timeout)
    sock.connect(str(sock_path))
    try:
        lines = [f"{method} {target} HTTP/1.1", "Host: localhost"]
        for k, v in headers.items():
            lines.append(f"{k}: {v}")
        if method == "POST":
            lines.append(f"Content-Length: {len(body)}")
        wire = ("\r\n".join(lines) + "\r\n\r\n").encode("ascii") + body
        sock.sendall(wire)
        sock.shutdown(socket.SHUT_WR)
        raw = bytearray()
        while True:
            part = sock.recv(8192)
            if not part:
                break
            raw.extend(part)
        head_bytes, _, resp_body = bytes(raw).partition(b"\r\n\r\n")
        head_lines = head_bytes.decode("utf-8", errors="replace").split("\r\n")
        status = int(head_lines[0].split()[1]) if head_lines and len(head_lines[0].split()) >= 2 else 0
        resp_headers: dict[str, str] = {}
        for line in head_lines[1:]:
            if ":" in line:
                k, v = line.split(":", 1)
                resp_headers[k.strip().lower()] = v.strip()
        return status, resp_headers, resp_body
    finally:
        sock.close()


def unix_open_sse(
    sock_path: pathlib.Path,
    target: str,
    session_id: str,
    timeout: float = 5.0,
) -> tuple[int, socket.socket | None]:
    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    sock.settimeout(timeout)
    sock.connect(str(sock_path))
    req = (
        f"GET {target} HTTP/1.1\r\n"
        f"Host: localhost\r\n"
        f"Accept: text/event-stream\r\n"
        f"MCP-Protocol-Version: 2025-11-25\r\n"
        f"Mcp-Session-Id: {session_id}\r\n\r\n"
    ).encode("ascii")
    sock.sendall(req)
    head = bytearray()
    while b"\r\n\r\n" not in head:
        part = sock.recv(1024)
        if not part:
            break
        head.extend(part)
    first = bytes(head).split(b"\r\n", 1)[0].decode("ascii", errors="replace")
    parts = first.split()
    status = int(parts[1]) if len(parts) >= 2 and parts[1].isdigit() else 0
    if status == 200:
        return status, sock
    sock.close()
    return status, None


def run_mcp_admin_torture(sock_path: pathlib.Path) -> list[socket.socket]:
    target = "/mcp?actor=Counter"
    init_body = json.dumps(
        {
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "adversarial-soak", "version": "0.1"},
            },
        }
    ).encode("utf-8")
    post_headers = {
        "Content-Type": "application/json",
        "Accept": "application/json",
        "MCP-Protocol-Version": "2025-11-25",
    }

    sessions: list[str] = []
    for _ in range(70):
        st, hdrs, _ = unix_http_request(sock_path, "POST", target, post_headers, init_body)
        assert st == 200, f"MCP initialize failed: {st}"
        sid = hdrs.get("mcp-session-id", "")
        assert sid, f"missing Mcp-Session-Id header: {hdrs}"
        sessions.append(sid)

    list_body = json.dumps(
        {"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}
    ).encode("utf-8")
    st_old, _, _ = unix_http_request(
        sock_path,
        "POST",
        target,
        {**post_headers, "Mcp-Session-Id": sessions[0]},
        list_body,
    )
    assert st_old == 404, f"expected oldest evicted session to return 404, got {st_old}"

    newest = sessions[-1]
    st_new, _, _ = unix_http_request(
        sock_path,
        "POST",
        target,
        {**post_headers, "Mcp-Session-Id": newest},
        list_body,
    )
    assert st_new == 200, f"expected newest session to return 200, got {st_new}"

    st_del, _, _ = unix_http_request(
        sock_path,
        "DELETE",
        target,
        {"Mcp-Session-Id": newest},
    )
    assert st_del == 204, f"expected DELETE /mcp to return 204, got {st_del}"

    st_after_del, _, _ = unix_http_request(
        sock_path,
        "POST",
        target,
        {**post_headers, "Mcp-Session-Id": newest},
        list_body,
    )
    assert st_after_del == 404, f"expected deleted session to return 404, got {st_after_del}"

    sse_sockets: list[socket.socket] = []
    for sid in sessions[-6:-2]:
        st_sse, s = unix_open_sse(sock_path, target, sid)
        assert st_sse == 200 and s is not None, f"expected SSE 200, got {st_sse}"
        sse_sockets.append(s)

    st_5th, s5 = unix_open_sse(sock_path, target, sessions[-2])
    if s5 is not None:
        s5.close()
    assert st_5th == 503, f"expected 5th SSE stream to return 503, got {st_5th}"

    st_while_sse, _, _ = unix_http_request(
        sock_path,
        "POST",
        target,
        {**post_headers, "Mcp-Session-Id": sessions[-2]},
        list_body,
    )
    assert st_while_sse == 200, f"expected POST /mcp while 4 SSE open to return 200, got {st_while_sse}"

    for s in sse_sockets[2:]:
        s.close()
    return sse_sockets[:2]


def sample_proc(pid: int) -> dict[str, int]:
    rss_kb = 0
    try:
        for line in pathlib.Path(f"/proc/{pid}/status").read_text().splitlines():
            if line.startswith("VmRSS:"):
                rss_kb = int(line.split()[1])
                break
    except OSError:
        pass
    try:
        fd_count = len(os.listdir(f"/proc/{pid}/fd"))
    except OSError:
        fd_count = 0
    return {"t": int(time.monotonic()), "rss_kb": rss_kb, "fd_count": fd_count}


def wait_ready(ready_file: pathlib.Path, proc: subprocess.Popen, timeout: float = 30.0) -> int:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            err = proc.stderr.read().decode("utf-8", errors="replace") if proc.stderr else ""
            raise RuntimeError(f"mo serve exited early ({proc.returncode}):\n{err}")
        if ready_file.is_file():
            text = ready_file.read_text().strip()
            if text:
                return int(json.loads(text)["port"])
        time.sleep(0.05)
    raise TimeoutError(f"timed out waiting for {ready_file}")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mo", default="target/release/mo", help="Path to mo binary")
    parser.add_argument("--seconds", type=int, default=60)
    parser.add_argument("--pushes", type=int, default=3)
    parser.add_argument("--schedulers", type=int, default=2)
    parser.add_argument("--metrics-out", type=str, default="")
    args = parser.parse_args()

    mo = str(pathlib.Path(args.mo).resolve())
    with tempfile.TemporaryDirectory(prefix="mo-adversarial-soak-") as tmp:
        root = pathlib.Path(tmp)
        app_dir = root / "app"
        app_dir.mkdir()
        data_dir = root / "data"
        data_dir.mkdir()
        admin_sock = root / "admin.sock"
        ready_file = root / "ready.json"
        (app_dir / "audit-log-mod.mo").write_text(AUDIT_MOD_SOURCE, encoding="utf-8")
        main_mo = app_dir / "main.mo"
        main_mo.write_text(build_app_source("v1"), encoding="utf-8")

        serve_cmd = [
            mo,
            "serve",
            str(main_mo),
            "--port",
            "0",
            "--bind",
            "127.0.0.1",
            "--data",
            str(data_dir),
            "--admin-socket",
            str(admin_sock),
            "--ready-file",
            str(ready_file),
            "--schedulers",
            str(args.schedulers),
            "--max-heap",
            "256MiB",
        ]
        proc = subprocess.Popen(
            serve_cmd,
            cwd=app_dir,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
        )
        stop_evt = threading.Event()
        kept_sse: list[socket.socket] = []
        slowloris_socks: list[socket.socket] = []
        slowloris_lock = threading.Lock()
        try:
            port = wait_ready(ready_file, proc)
            lock = threading.Lock()
            counters = {
                "health_ok": 0,
                "inc_ok": 0,
                "echo_ok": 0,
                "http_err": 0,
                "ws_ok": 0,
                "ws_err": 0,
                "ws_flood_blocked": 0,
                "chunk_flood_blocked": 0,
                "oversized_chunk_blocked": 0,
                "bad_push_rejected": 0,
                "valid_pushes": 0,
            }
            errors: list[str] = []
            versions_seen: set[str] = set()

            def http_worker(wid: int) -> None:
                seq = 0
                while not stop_evt.is_set():
                    seq += 1
                    try:
                        st_h, body_h = http_req(port, "GET", "/health")
                        if st_h == 200:
                            ver = json.loads(body_h.decode())["version"]
                            with lock:
                                counters["health_ok"] += 1
                                versions_seen.add(ver)
                        else:
                            with lock:
                                counters["http_err"] += 1
                                if len(errors) < 20:
                                    errors.append(f"w{wid} health {st_h}")

                        st_i, body_i = http_req(port, "POST", "/inc")
                        if st_i == 200:
                            ver = json.loads(body_i.decode())["version"]
                            with lock:
                                counters["inc_ok"] += 1
                                versions_seen.add(ver)
                        else:
                            with lock:
                                counters["http_err"] += 1
                                if len(errors) < 20:
                                    errors.append(f"w{wid} inc {st_i}")

                        if seq % 4 == 0:
                            st_e, body_e = http_req(port, "POST", "/echo", body=b"hello-ok")
                            if st_e == 200 and body_e == b"len:8":
                                with lock:
                                    counters["echo_ok"] += 1
                            else:
                                with lock:
                                    counters["http_err"] += 1
                                    if len(errors) < 20:
                                        errors.append(f"w{wid} echo {st_e} {body_e!r}")
                    except Exception as exc:
                        with lock:
                            counters["http_err"] += 1
                            if len(errors) < 20:
                                errors.append(f"w{wid} exc: {exc}")
                    time.sleep(0.01)

            def ws_worker() -> None:
                seq = 0
                while not stop_evt.is_set():
                    seq += 1
                    try:
                        reply = ws_echo(port, f"ping-{seq}")
                        if reply.startswith("v") and reply.endswith(f":ping-{seq}"):
                            with lock:
                                counters["ws_ok"] += 1
                        else:
                            with lock:
                                counters["ws_err"] += 1
                                if len(errors) < 20:
                                    errors.append(f"ws bad reply: {reply!r}")
                    except Exception as exc:
                        with lock:
                            counters["ws_err"] += 1
                            if len(errors) < 20:
                                errors.append(f"ws exc: {exc}")
                    time.sleep(0.05)

            def attack_worker() -> None:
                while not stop_evt.is_set():
                    if attack_ws_fragment_flood(port):
                        with lock:
                            counters["ws_flood_blocked"] += 1
                    st_cf = attack_http_chunk_flood(port)
                    if st_cf in (400, 413):
                        with lock:
                            counters["chunk_flood_blocked"] += 1
                    st_oc = attack_http_oversized_chunk(port)
                    if st_oc in (400, 413):
                        with lock:
                            counters["oversized_chunk_blocked"] += 1
                    time.sleep(0.2)

            def slowloris_worker() -> None:
                while not stop_evt.is_set():
                    with slowloris_lock:
                        alive: list[socket.socket] = []
                        for s in slowloris_socks:
                            try:
                                s.sendall(b"a")
                                alive.append(s)
                            except OSError:
                                s.close()
                        while len(alive) < 16 and not stop_evt.is_set():
                            try:
                                s = socket.create_connection(("127.0.0.1", port), timeout=2.0)
                                s.settimeout(2.0)
                                s.sendall(b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Slow: ")
                                alive.append(s)
                            except OSError:
                                break
                        slowloris_socks[:] = alive
                    stop_evt.wait(0.5)

            threads = [
                threading.Thread(target=http_worker, args=(0,), daemon=True),
                threading.Thread(target=http_worker, args=(1,), daemon=True),
                threading.Thread(target=ws_worker, daemon=True),
                threading.Thread(target=attack_worker, daemon=True),
                threading.Thread(target=slowloris_worker, daemon=True),
            ]
            for t in threads:
                t.start()

            samples: list[dict[str, int]] = []
            soak_start = time.monotonic()
            total_s = max(args.seconds, 8)
            soak_end = soak_start + total_s
            push_interval = total_s / (args.pushes + 2)
            next_push_at = soak_start + push_interval
            next_sample_at = soak_start
            bad_push_done = False
            mcp_done = False
            current_gen = 1

            while time.monotonic() < soak_end:
                now = time.monotonic()
                if now >= next_sample_at:
                    samples.append(sample_proc(proc.pid))
                    next_sample_at = now + min(15.0, max(2.0, total_s / 10.0))

                if not mcp_done and now >= soak_start + 1.5:
                    kept_sse = run_mcp_admin_torture(admin_sock)
                    mcp_done = True

                if not bad_push_done and now >= next_push_at:
                    bad_dir = root / "cand-bad"
                    bad_dir.mkdir(exist_ok=True)
                    (bad_dir / "audit-log-mod.mo").write_text(AUDIT_MOD_SOURCE, encoding="utf-8")
                    bad_mo = bad_dir / "main.mo"
                    bad_mo.write_text(build_app_source("v-bad", bad_init=True), encoding="utf-8")
                    bad_res = subprocess.run(
                        [mo, "push", str(bad_mo), "--admin-socket", str(admin_sock)],
                        cwd=bad_dir,
                        capture_output=True,
                        text=True,
                        check=False,
                    )
                    assert bad_res.returncode != 0, (
                        f"expected bad global-init push to fail, got 0:\n{bad_res.stdout}\n{bad_res.stderr}"
                    )
                    counters["bad_push_rejected"] += 1
                    bad_push_done = True
                    next_push_at = soak_start + push_interval * 2
                elif bad_push_done and current_gen <= args.pushes and now >= next_push_at:
                    current_gen += 1
                    ver = f"v{current_gen}"
                    cand_dir = root / f"cand-{ver}"
                    cand_dir.mkdir(exist_ok=True)
                    (cand_dir / "audit-log-mod.mo").write_text(AUDIT_MOD_SOURCE, encoding="utf-8")
                    cand_mo = cand_dir / "main.mo"
                    cand_mo.write_text(build_app_source(ver), encoding="utf-8")
                    push_res = subprocess.run(
                        [mo, "push", str(cand_mo), "--admin-socket", str(admin_sock)],
                        cwd=cand_dir,
                        capture_output=True,
                        text=True,
                        check=False,
                    )
                    if push_res.returncode != 0:
                        stop_evt.set()
                        raise SystemExit(
                            f"mo push {ver} failed ({push_res.returncode}):\n"
                            f"{push_res.stdout}\n{push_res.stderr}"
                        )
                    counters["valid_pushes"] += 1
                    next_push_at = soak_start + push_interval * (current_gen + 1)
                time.sleep(0.1)

            stop_evt.set()
            with slowloris_lock:
                for s in slowloris_socks:
                    s.close()
                slowloris_socks.clear()
            for t in threads:
                t.join(timeout=10.0)

            time.sleep(0.2)
            samples.append(sample_proc(proc.pid))

            st_st, body_st = http_req(port, "GET", "/stats")
            assert st_st == 200, (st_st, body_st)
            final_stats = json.loads(body_st.decode())

            term_start = time.monotonic()
            proc.terminate()
            try:
                rc = proc.wait(timeout=5.0)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=5.0)
                raise AssertionError("mo serve did not exit within 5s of SIGTERM with open SSE streams")
            shutdown_s = round(time.monotonic() - term_start, 3)

            for s in kept_sse:
                s.close()
            kept_sse.clear()

            rss_vals = [s["rss_kb"] for s in samples if s["rss_kb"] > 0]
            fd_vals = [s["fd_count"] for s in samples if s["fd_count"] > 0]
            metrics = {
                "soak_seconds": round(time.monotonic() - soak_start, 2),
                "schedulers": args.schedulers,
                "counters": counters,
                "errors": errors,
                "versions_observed": sorted(versions_seen),
                "final_stats": final_stats,
                "shutdown_seconds": shutdown_s,
                "exit_code": rc,
                "rss_kb": {
                    "min": min(rss_vals) if rss_vals else 0,
                    "max": max(rss_vals) if rss_vals else 0,
                    "first": rss_vals[0] if rss_vals else 0,
                    "last": rss_vals[-1] if rss_vals else 0,
                },
                "fd_count": {
                    "min": min(fd_vals) if fd_vals else 0,
                    "max": max(fd_vals) if fd_vals else 0,
                    "last": fd_vals[-1] if fd_vals else 0,
                },
            }
            if args.metrics_out:
                pathlib.Path(args.metrics_out).write_text(json.dumps(metrics, indent=2))

            assert rc == 0, f"expected clean exit 0 on SIGTERM, got {rc}"
            assert mcp_done, "MCP admin torture did not run"
            assert counters["http_err"] == 0, f"HTTP errors: {counters} {errors}"
            assert counters["ws_err"] == 0, f"WS errors: {counters} {errors}"
            assert counters["health_ok"] > 0 and counters["inc_ok"] > 0 and counters["ws_ok"] > 0
            assert counters["ws_flood_blocked"] > 0, f"WS flood never blocked: {counters}"
            assert counters["chunk_flood_blocked"] > 0, f"chunk flood never blocked: {counters}"
            assert counters["oversized_chunk_blocked"] > 0, f"oversized chunk never blocked: {counters}"
            assert counters["bad_push_rejected"] == 1, f"bad push not rejected: {counters}"
            assert counters["valid_pushes"] == args.pushes, f"valid pushes mismatch: {counters}"
            expected_ver = f"v{args.pushes + 1}"
            assert final_stats["version"] == expected_ver, final_stats
            assert final_stats["count"] == counters["inc_ok"], (final_stats, counters)
            assert final_stats["audit"] == counters["inc_ok"], (final_stats, counters)

            print(
                f"adversarial-soak: PASS soak={metrics['soak_seconds']}s "
                f"pushes={counters['valid_pushes']} bad_rejected={counters['bad_push_rejected']} "
                f"http_ok={counters['health_ok']+counters['inc_ok']+counters['echo_ok']} "
                f"inc={final_stats['count']} ws_ok={counters['ws_ok']} "
                f"ws_1009={counters['ws_flood_blocked']} chunk_4xx={counters['chunk_flood_blocked']} "
                f"oversized_4xx={counters['oversized_chunk_blocked']} "
                f"shutdown={shutdown_s}s "
                f"rss_kb={metrics['rss_kb']['first']}->{metrics['rss_kb']['last']} "
                f"fds={metrics['fd_count']['min']}..{metrics['fd_count']['max']}(last={metrics['fd_count']['last']})"
            )
        finally:
            stop_evt.set()
            with slowloris_lock:
                for s in slowloris_socks:
                    s.close()
                slowloris_socks.clear()
            for s in kept_sse:
                s.close()
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait(timeout=5)


if __name__ == "__main__":
    main()
