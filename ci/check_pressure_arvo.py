#!/usr/bin/env python3
"""Domain 1 pressure harness: full-stack Arvo web app built via `mo kit add`.

Exercises:
- Real `mo kit add arvo-auth`, `arvo-web`, `worker-pool` into a clean temp workspace
- Zero-socket `WebTest` + `mo test --receipt` verification
- `HttpServer.with_tls` loopback HTTPS
- `Web.with_openapi` (`/openapi.json` & `/docs`)
- `arvo-auth` AES-256-GCM SQLite sessions + double-submit CSRF + audit trail
- `arvo-web` Inertia responses + SQLite migrations + flash
- `Web.PubSub` live SSE (`/events`) + WebSocket (`/ws`) + persistent swapped relay
- `worker-pool` supervised SQLite background jobs
- Sustained multi-threaded load across N sequential live `mo push` upgrades
  checking each generation over HTTP, SSE and WS, reconciling jobs and sampling RSS/FDs.
"""

import argparse
import base64
import hashlib
import http.client
import json
import os
import pathlib
import socket
import ssl
import struct
import subprocess
import sys
import tempfile
import threading
import time


def generate_self_signed_tls(work_dir: pathlib.Path) -> tuple[pathlib.Path, pathlib.Path]:
    cert = work_dir / "tls-cert.pem"
    key = work_dir / "tls-key.pem"
    subprocess.run(
        [
            "openssl",
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-keyout",
            str(key),
            "-out",
            str(cert),
            "-days",
            "1",
            "-nodes",
            "-subj",
            "/CN=127.0.0.1",
            "-addext",
            "subjectAltName=IP:127.0.0.1,DNS:localhost",
        ],
        check=True,
        capture_output=True,
    )
    return cert, key


def build_arvo_main(version: str) -> str:
    return f'''module Main
use Audit
use Auth
use Flash
use HttpServer
use Inertia
use Jobs
use Json
use Migrations
use Process
use Session
use Web
use WebTest
use Worker

struct NoteInput
  title: Text
end

struct NoteRow
  id: Int
  title: Text
  created_by: Text
end

struct CountRow
  n: Int
end

struct JobCounts
  total: Int
  completed: Int
  pending: Int
  failed: Int
end

struct AppSummary
  version: Text
  http_hits: Int
  relay_ticks: Int
  relay_ok: Int
  relay_ps_id: Text
  jobs_done: Int
  notes_count: Int
end

enum AppError
  Unauthenticated
  Forbidden
  BadInput(reason: Text)
  ServerFailed(reason: Text)
end

struct LedgerState
  http_hits: Int
  relay_ready: Bool
  relay_ps_id: Text
  relay_ticks: Int
  relay_ok: Int
  jobs_done: Int
  versions_seen: List(Text)
end

durable actor AppLedger
  state LedgerState = LedgerState(
    http_hits: 0,
    relay_ready: false,
    relay_ps_id: "",
    relay_ticks: 0,
    relay_ok: 0,
    jobs_done: 0,
    versions_seen: []
  )
  calls hit, relay_ready, mark_relay, record_tick, record_job, snapshot
end

fn hit(s: LedgerState, _at: Time, ver: Text) : (LedgerState, Int)
  n = s.http_hits + 1
  vers = if s.versions_seen.contains?(ver): s.versions_seen else: s.versions_seen.append(ver)
  (
    LedgerState(
      http_hits: n,
      relay_ready: s.relay_ready,
      relay_ps_id: s.relay_ps_id,
      relay_ticks: s.relay_ticks,
      relay_ok: s.relay_ok,
      jobs_done: s.jobs_done,
      versions_seen: vers
    ),
    n
  )
end

fn relay_ready(s: LedgerState, _at: Time) : Bool
  s.relay_ready
end

fn mark_relay(s: LedgerState, _at: Time, ps_id: Text) : (LedgerState, Unit)
  (
    LedgerState(
      http_hits: s.http_hits,
      relay_ready: true,
      relay_ps_id: ps_id,
      relay_ticks: s.relay_ticks,
      relay_ok: s.relay_ok,
      jobs_done: s.jobs_done,
      versions_seen: s.versions_seen
    ),
    Unit
  )
end

fn record_tick(s: LedgerState, _at: Time, ver: Text, ps_id: Text, ok: Bool) : (LedgerState, Unit)
  vers = if s.versions_seen.contains?(ver): s.versions_seen else: s.versions_seen.append(ver)
  ok_add = if ok and ps_id == s.relay_ps_id: 1 else: 0
  (
    LedgerState(
      http_hits: s.http_hits,
      relay_ready: s.relay_ready,
      relay_ps_id: s.relay_ps_id,
      relay_ticks: s.relay_ticks + 1,
      relay_ok: s.relay_ok + ok_add,
      jobs_done: s.jobs_done,
      versions_seen: vers
    ),
    Unit
  )
end

fn record_job(s: LedgerState, _at: Time) : (LedgerState, Unit)
  (
    LedgerState(
      http_hits: s.http_hits,
      relay_ready: s.relay_ready,
      relay_ps_id: s.relay_ps_id,
      relay_ticks: s.relay_ticks,
      relay_ok: s.relay_ok,
      jobs_done: s.jobs_done + 1,
      versions_seen: s.versions_seen
    ),
    Unit
  )
end

struct LedgerView
  http_hits: Int
  relay_ps_id: Text
  relay_ticks: Int
  relay_ok: Int
  jobs_done: Int
end

fn snapshot(s: LedgerState, _at: Time) : LedgerView
  LedgerView(
    http_hits: s.http_hits,
    relay_ps_id: s.relay_ps_id,
    relay_ticks: s.relay_ticks,
    relay_ok: s.relay_ok,
    jobs_done: s.jobs_done
  )
end

struct Ctx
  sql: Sqlite
  clock: Clock
  rng: SecureRandom
  procs: Processes
  ledger: AppLedger
  pubsub: Pid(Web.PubSubCmd(Text))
  session_key: Bytes
  db_path: Text
end

fn app_migrations() : List(Migrations.Migration)
  [
    Migrations.Migration(
      version: 1,
      name: "init_arvo_pressure",
      sql: "#{{Session.schema_sql()}}\\n#{{Audit.schema_sql()}}\\n#{{Jobs.schema_sql()}}\\nCREATE TABLE IF NOT EXISTS notes (id INTEGER PRIMARY KEY AUTOINCREMENT, title TEXT NOT NULL, created_by TEXT NOT NULL) STRICT;"
    )
  ]
end

fn open_and_migrate(sql: Sqlite, clock: Clock, path: Text) : Result(Sqlite.Database, AppError)
  db = case sql.open(path)
    Ok(d): d
    Error(e): return Error(ServerFailed(reason: "#{{e}}"))
  end
  case Migrations.run(db, clock, app_migrations())
    Ok(_): Ok(db)
    Error(e): Error(ServerFailed(reason: "#{{e}}"))
  end
end

fn inertia_cfg() : Inertia.InertiaConfig
  Inertia.dev_config("Arvo Pressure {version}", "https://127.0.0.1:5173", "src/main.tsx", "")
end

fn session_cfg() : Session.SessionConfig
  Session.default_config(true)
end

fn error_response(err: AppError) : HttpServer.Response
  status = case err
    Unauthenticated: 401
    Forbidden: 403
    BadInput(reason: _): 422
    ServerFailed(reason: _): 500
  end
  HttpServer.json_status(status, err)
end

fn handle_health(ctx: Ctx, _wctx: Web.Context) : HttpServer.Response
  n = ctx.ledger.hit("{version}")
  HttpServer.encoded_json_response(
    200,
    Json.Object({{"version": Json.String("{version}"), "hits": Json.int(n)}})
  )
end

fn handle_login(ctx: Ctx, wctx: Web.Context) : HttpServer.Response
  db = case open_and_migrate(ctx.sql, ctx.clock, ctx.db_path)
    Ok(d): d
    Error(e): return error_response(e)
  end
  email = wctx.request.query_param("email") or "ada@arvo.local"
  if not Auth.email_allowed?(email, ["ada@arvo.local", "robert@arvo.local"])
    return error_response(Forbidden)
  end
  case Session.create(db, ctx.rng, ctx.clock, ctx.session_key, Auth.normalize_email(email), session_cfg())
    Error(e): error_response(ServerFailed(reason: "#{{e}}"))
    Ok((sess, sealed)):
      flashed = Flash.attach(
        HttpServer.encoded_json_response(
          200,
          Json.Object(
            {{
              "member": Json.String(sess.member_id),
              "csrf": Json.String(sess.csrf_token),
              "version": Json.String("{version}")
            }}
          )
        ),
        ctx.rng,
        ctx.session_key,
        Flash.with_notice("signed in"),
        true
      )
      Auth.login_response(flashed, sess, sealed, session_cfg())
  end
end

fn handle_home(ctx: Ctx, wctx: Web.Context) : HttpServer.Response
  db = case open_and_migrate(ctx.sql, ctx.clock, ctx.db_path)
    Ok(d): d
    Error(e): return error_response(e)
  end
  sess = case Session.load(wctx.request, db, ctx.clock, ctx.session_key, session_cfg())
    Ok(Some(s)): s
    Ok(None): return error_response(Unauthenticated)
    Error(e): return error_response(ServerFailed(reason: "#{{e}}"))
  end
  Inertia.render(
    wctx.request,
    inertia_cfg(),
    "Dashboard",
    {{"member": Json.String(sess.member_id), "version": Json.String("{version}")}},
    {{"app": Json.String("arvo-pressure")}}
  )
end

fn handle_create_note(ctx: Ctx, wctx: Web.Context, body: NoteInput) : Result(NoteRow, AppError)
  if body.title.trim.empty?
    return Error(BadInput(reason: "title required"))
  end
  db = try open_and_migrate(ctx.sql, ctx.clock, ctx.db_path)
  sess = case Session.load(wctx.request, db, ctx.clock, ctx.session_key, session_cfg())
    Ok(Some(s)): s
    Ok(None): return Error(Unauthenticated)
    Error(e): return Error(ServerFailed(reason: "#{{e}}"))
  end
  if not Auth.require_csrf(wctx.request, sess)
    return Error(Forbidden)
  end
  _ins = case db.execute(
    "INSERT INTO notes (title, created_by) VALUES (?, ?)",
    [Sqlite.String(body.title), Sqlite.String(sess.member_id)]
  )
    Ok(n): n
    Error(e): return Error(ServerFailed(reason: "#{{e}}"))
  end
  note_id = case db.query("SELECT last_insert_rowid() AS n", [])
    Ok(rows):
      case Sqlite.decode[CountRow](rows)
        Ok(list):
          case list.first
            Some(c): c.n
            None: 1
          end
        Error(_): 1
      end
    Error(_): 1
  end
  _aud = case Audit.record(
    db,
    ctx.rng,
    ctx.clock,
    sess.member_id,
    "note.create",
    "notes",
    "#{{note_id}}",
    None,
    Some(Json.Object({{"title": Json.String(body.title)}})),
    None,
    None
  )
    Ok(_): Unit
    Error(e): return Error(ServerFailed(reason: "#{{e}}"))
  end
  _job = case Jobs.enqueue(
    db,
    ctx.rng,
    ctx.clock,
    "index_note",
    Json.Object({{"id": Json.int(note_id), "title": Json.String(body.title)}})
  )
    Ok(_): Unit
    Error(e): return Error(ServerFailed(reason: "#{{e}}"))
  end
  case Web.pubsub_publish(ctx.pubsub, "notes", "{version}:#{{body.title}}")
    Ok(_): Unit
    Error(_): Unit
  end
  _ = ctx.ledger.hit("{version}")
  Ok(NoteRow(id: note_id, title: body.title, created_by: sess.member_id))
end

fn handle_stats(ctx: Ctx, _wctx: Web.Context) : Result(AppSummary, AppError)
  db = try open_and_migrate(ctx.sql, ctx.clock, ctx.db_path)
  notes_count = case db.query("SELECT COUNT(*) AS n FROM notes", [])
    Ok(rows):
      case Sqlite.decode[CountRow](rows)
        Ok(list):
          case list.first
            Some(c): c.n
            None: 0
          end
        Error(e): return Error(ServerFailed(reason: "#{{e}}"))
      end
    Error(e): return Error(ServerFailed(reason: "#{{e}}"))
  end
  snap = ctx.ledger.snapshot
  Ok(
    AppSummary(
      version: "{version}",
      http_hits: snap.http_hits,
      relay_ticks: snap.relay_ticks,
      relay_ok: snap.relay_ok,
      relay_ps_id: snap.relay_ps_id,
      jobs_done: snap.jobs_done,
      notes_count: notes_count
    )
  )
end

fn handle_jobs_status(ctx: Ctx, _wctx: Web.Context) : HttpServer.Response
  db = case open_and_migrate(ctx.sql, ctx.clock, ctx.db_path)
    Ok(d): d
    Error(e): return error_response(e)
  end
  rows = case db.query(
    "SELECT COUNT(*) AS total, COUNT(*) FILTER (WHERE state = 'completed') AS completed, COUNT(*) FILTER (WHERE state IN ('pending', 'running')) AS pending, COUNT(*) FILTER (WHERE state = 'failed') AS failed FROM arvo_jobs",
    []
  )
    Ok(r): r
    Error(e): return error_response(ServerFailed(reason: "#{{e}}"))
  end
  case Sqlite.decode[JobCounts](rows)
    Ok(counts): HttpServer.json_status(200, counts.first or stop "job aggregate returned no row")
    Error(e): error_response(ServerFailed(reason: "#{{e}}"))
  end
end

fn handle_sse(ctx: Ctx, _wctx: Web.Context, stream: HttpServer.SseStream) : Unit
  case ctx.procs.open_mailbox[Text](8)
    Error(_): stream.close
    Ok((sub_pid, sub_box)):
      case Web.pubsub_subscribe(ctx.procs, ctx.pubsub, "sse-ping", sub_pid)
        Ok(_):
          case Web.pubsub_publish(ctx.pubsub, "sse-ping", "live-{version}")
            Ok(_): Unit
            Error(_): Unit
          end
          msg = case sub_box.receive(2.seconds)
            Ok(m): m
            Error(_): "timeout"
          end
          case HttpServer.send(
            stream,
            HttpServer.SseEvent(event: Some("ping"), id: Some("1"), data: msg)
          )
            Ok(_): Unit
            Error(_): Unit
          end
          case Web.pubsub_unsubscribe(ctx.pubsub, "sse-ping", sub_pid)
            Ok(_): Unit
            Error(_): Unit
          end
        Error(_): Unit
      end
      sub_box.close
      stream.close
  end
end

fn handle_ws(ctx: Ctx, _wctx: Web.Context, sock: HttpServer.WebSocket) : Unit
  case ctx.procs.open_mailbox[Text](8)
    Error(_):
      case sock.close(1011, "mailbox")
        Ok(_): Unit
        Error(_): Unit
      end
    Ok((sub_pid, sub_box)):
      case Web.pubsub_subscribe(ctx.procs, ctx.pubsub, "ws-echo", sub_pid)
        Ok(_):
          case sock.receive(5.seconds)
            Ok(HttpServer.WsText(msg)):
              case Web.pubsub_publish(ctx.pubsub, "ws-echo", "{version}:#{{msg}}")
                Ok(_): Unit
                Error(_): Unit
              end
              reply = case sub_box.receive(2.seconds)
                Ok(v): v
                Error(_): "timeout"
              end
              case sock.send_text(reply)
                Ok(_): Unit
                Error(_): Unit
              end
            Ok(_) | Error(_): Unit
          end
          case Web.pubsub_unsubscribe(ctx.pubsub, "ws-echo", sub_pid)
            Ok(_): Unit
            Error(_): Unit
          end
        Error(_): Unit
      end
      sub_box.close
      case sock.close(1000, "done")
        Ok(_): Unit
        Error(_): Unit
      end
  end
end

fn build_router() : Web.Router(Ctx)
  base = Web.new[Ctx]().get("/health", handle_health).post("/login", handle_login).get(
    "/",
    handle_home
  ).post_json_status[Ctx, NoteInput, NoteRow, AppError](
    "/notes",
    "Create a note and enqueue background index job",
    201,
    handle_create_note,
    error_response
  ).get_json[Ctx, AppSummary, AppError](
    "/stats",
    "Return app and relay summary",
    handle_stats,
    error_response
  ).get("/jobs", handle_jobs_status).sse("/events", handle_sse).ws("/ws", handle_ws)
  Web.with_openapi(base, "Arvo Pressure", "0.9.5")
end

fn relay_loop(inbox: Mailbox(Unit), state: (Processes, Pid(Web.PubSubCmd(Text)), AppLedger, Int)) : Unit
  (procs, ps, ledger, seq_init) = state
  var seq = seq_init
  var running = true
  while running
    case inbox.receive_signal(100.milliseconds)
      Ok(Process.CodeSwap):
        case Process.swap(inbox, relay_loop, (procs, ps, ledger, seq))
          Ok(_): running = false
          Error(_): running = false
        end
      Error(Process.TimedOut):
        case procs.open_mailbox[Text](4)
          Error(_): running = false
          Ok((sub_pid, sub_box)):
            topic = "relay-#{{seq}}"
            case Web.pubsub_subscribe(procs, ps, topic, sub_pid)
              Ok(_): Unit
              Error(_): Unit
            end
            case Web.pubsub_publish(ps, topic, "{version}:#{{seq}}")
              Ok(_): Unit
              Error(_): Unit
            end
            got = case sub_box.receive(2.seconds)
              Ok(v): v == "{version}:#{{seq}}"
              Error(_): false
            end
            case Web.pubsub_unsubscribe(ps, topic, sub_pid)
              Ok(_): Unit
              Error(_): Unit
            end
            sub_box.close
            ledger.record_tick("{version}", ps.id.to_text, got)
            seq = seq + 1
        end
      else:
        running = false
    end
  end
end

fn main(
  http: HttpServer,
  procs: Processes,
  sql: Sqlite,
  files: ReadFiles,
  clock: Clock,
  rng: SecureRandom,
  env: Env,
  ledger: AppLedger
)
  host = env.get("MO_BIND") or "127.0.0.1"
  port = (env.get("MO_PORT") or "0").to_int or 0
  db_path = env.get("ARVO_DB") or "arvo-pressure.sqlite"
  cert_path = env.get("ARVO_TLS_CERT") or "tls-cert.pem"
  key_path = env.get("ARVO_TLS_KEY") or "tls-key.pem"
  key_hex = env.get("ARVO_SESSION_KEY_HEX") or "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
  session_key = Bytes.from_hex(key_hex) or stop "invalid session key"
  cert_pem = files.read_bytes(cert_path) or stop "missing TLS cert"
  key_pem = files.read_bytes(key_path) or stop "missing TLS key"

  _db = case open_and_migrate(sql, clock, db_path)
    Ok(d): d
    Error(e): stop "migrate failed: #{{e}}"
  end

  if not ledger.relay_ready
    persistent_ps = Web.pubsub_start[Text](procs) or stop "persistent pubsub"
    ledger.mark_relay(persistent_ps.id.to_text)
    _ = procs.spawn[Unit](
      Process.SpawnOptions(mailbox_capacity: 64, max_heap_bytes: 1073741824),
      fn(ctrl_inbox)
        relay_loop(ctrl_inbox, (procs, persistent_ps, ledger, 1))
      end
    ) or stop "spawn relay"
  end

  req_ps = Web.pubsub_start[Text](procs) or stop "req pubsub"
  worker_cfg = Jobs.WorkerConfig(
    sql: sql,
    db_path: db_path,
    clock: clock,
    poll_interval: 25.milliseconds,
    stale_after_seconds: 60,
    context: ledger,
    handler: fn(_job, l)
      l.record_job
      Ok(Unit)
    end
  )
  pool = Worker.start_pool(procs, Worker.PoolConfig(worker_count: 2, config: worker_cfg)) or
    stop "worker pool"

  cfg = HttpServer.with_tls(HttpServer.config(host, port), cert_pem, key_pem)
  listener = case HttpServer.listen(http, cfg)
    Ok(l): l
    Error(e): stop "listen failed: #{{e}}"
  end
  ctx = Ctx(
    sql: sql,
    clock: clock,
    rng: rng,
    procs: procs,
    ledger: ledger,
    pubsub: req_ps,
    session_key: session_key,
    db_path: db_path
  )
  case Web.serve(build_router(), ctx, listener, procs)
    Ok(_): Unit
    Error(_): Unit
  end
  clock.sleep(300.milliseconds)
  Worker.stop_pool(pool)
  _ = Web.pubsub_stop(procs, req_ps)
  Unit
end

test "zero-socket WebTest exercises Arvo auth, CSRF, Inertia, OpenAPI, and SQLite jobs"
  sql = Sqlite.in_memory()
  t0 = Time.parse("2026-12-08T12:00:00Z") or stop "t0"
  clock = Clock.fixed(t0)
  rng = SecureRandom.seeded(99)
  procs = Processes.simulated(17)
  ledger = Actor.start_at(AppLedger, t0)
  ps = Web.pubsub_start[Text](procs) or stop "ps"
  key = Bytes.from_hex("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef") or stop "key"
  ctx = Ctx(
    sql: sql,
    clock: clock,
    rng: rng,
    procs: procs,
    ledger: ledger,
    pubsub: ps,
    session_key: key,
    db_path: "mem.db"
  )
  router = build_router()

  oas = Web.handle(router, ctx, HttpServer.get("/openapi.json"))
  assert oas.status == 200
  assert (oas.body.decode_utf8 or "").contains?("\\"openapi\\":\\"3.1")
  docs = Web.handle(router, ctx, HttpServer.get("/docs"))
  assert docs.status == 200

  unauth = Web.handle(router, ctx, HttpServer.get("/"))
  assert unauth.status == 401

  c0 = WebTest.with_inertia(WebTest.new(), "dev")
  login_res = Web.handle(router, ctx, WebTest.prepare(c0, HttpServer.post("/login?email=ada@arvo.local")))
  assert login_res.status == 200
  c1 = WebTest.absorb(c0, login_res)

  home_res = Web.handle(router, ctx, WebTest.prepare(c1, HttpServer.get("/")))
  assert home_res.status == 200
  assert WebTest.inertia_page(home_res) is Ok(page) and page.component == "Dashboard"

  no_csrf = Web.handle(
    router,
    ctx,
    WebTest.prepare_without_csrf(c1, HttpServer.post("/notes").with_json(NoteInput(title: "blocked")))
  )
  assert no_csrf.status == 403

  ok_note = Web.handle(
    router,
    ctx,
    WebTest.prepare(c1, HttpServer.post("/notes").with_json(NoteInput(title: "hello-arvo")))
  )
  assert ok_note.status == 201
  assert Web.pubsub_stop(procs, ps)
end
'''


def tls_context() -> ssl.SSLContext:
    ctx = ssl.create_default_context()
    ctx.check_hostname = False
    ctx.verify_mode = ssl.CERT_NONE
    return ctx


def https_request(
    port: int,
    method: str,
    path: str,
    headers: dict[str, str] | None = None,
    body: bytes | None = None,
    timeout: float = 5.0,
) -> tuple[int, list[tuple[str, str]], bytes]:
    conn = http.client.HTTPSConnection("127.0.0.1", port, timeout=timeout, context=tls_context())
    try:
        conn.request(method, path, body=body, headers=headers or {})
        resp = conn.getresponse()
        data = resp.read()
        return resp.status, resp.getheaders(), data
    finally:
        conn.close()


def https_sse_check(port: int, timeout: float = 5.0) -> tuple[int, str]:
    conn = http.client.HTTPSConnection("127.0.0.1", port, timeout=timeout, context=tls_context())
    try:
        conn.request("GET", "/events")
        resp = conn.getresponse()
        data = resp.read().decode("utf-8", errors="replace")
        return resp.status, data
    finally:
        conn.close()


def masked_ws_frame(opcode: int, payload: bytes) -> bytes:
    mask = b"\x12\x34\x56\x78"
    header = bytearray([0x80 | (opcode & 0x0F)])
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


def recv_exact(sock: ssl.SSLSocket, n: int) -> bytes:
    buf = bytearray()
    while len(buf) < n:
        chunk = sock.recv(n - len(buf))
        if not chunk:
            raise EOFError("unexpected EOF on WS socket")
        buf.extend(chunk)
    return bytes(buf)


def read_ws_frame(sock: ssl.SSLSocket) -> tuple[int, bytes]:
    b0, b1 = recv_exact(sock, 2)
    opcode = b0 & 0x0F
    length = b1 & 0x7F
    if length == 126:
        length = struct.unpack("!H", recv_exact(sock, 2))[0]
    elif length == 127:
        length = struct.unpack("!Q", recv_exact(sock, 8))[0]
    return opcode, recv_exact(sock, length)


def https_ws_echo(port: int, msg: str, timeout: float = 5.0) -> str:
    raw = socket.create_connection(("127.0.0.1", port), timeout=timeout)
    sock = tls_context().wrap_socket(raw, server_hostname="127.0.0.1")
    sock.settimeout(timeout)
    try:
        key = base64.b64encode(os.urandom(16)).decode("ascii")
        expected_accept = base64.b64encode(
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
        if not head_text.startswith("HTTP/1.1 101 ") or expected_accept not in head_text:
            raise RuntimeError(f"WS handshake failed: {head_text!r}")
        sock.sendall(masked_ws_frame(0x1, msg.encode("utf-8")))
        op, payload = read_ws_frame(sock)
        if op != 0x1:
            raise RuntimeError(f"unexpected WS opcode {op}")
        return payload.decode("utf-8")
    finally:
        sock.close()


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


def parse_cookies(headers: list[tuple[str, str]]) -> dict[str, str]:
    jar: dict[str, str] = {}
    for k, v in headers:
        if k.lower() == "set-cookie":
            first = v.split(";", 1)[0]
            if "=" in first:
                ck, cv = first.split("=", 1)
                jar[ck.strip()] = cv.strip()
    return jar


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


def percentile(values: list[float], pct: float) -> float:
    if not values:
        return 0.0
    ordered = sorted(values)
    idx = min(len(ordered) - 1, int(len(ordered) * pct))
    return round(ordered[idx], 3)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mo", help="Path to mo binary")
    parser.add_argument("--soak-seconds", type=int, default=120)
    parser.add_argument("--pushes", type=int, default=3)
    parser.add_argument("--schedulers", type=int, default=4)
    parser.add_argument("--metrics-out", type=str, default="")
    args = parser.parse_args()

    if args.pushes < 0 or args.soak_seconds <= 0:
        parser.error("pushes must be nonnegative and soak duration positive")
    mo = str(pathlib.Path(args.mo).resolve())
    with tempfile.TemporaryDirectory(prefix="mo-pressure-arvo-") as tmp:
        root = pathlib.Path(tmp)
        app_dir = root / "app"
        data_dir = root / "data"
        data_dir.mkdir()
        admin_sock = root / "admin.sock"
        ready_file = root / "ready.json"

        for kit in ("arvo-auth", "arvo-web", "worker-pool"):
            res = subprocess.run(
                [mo, "kit", "add", kit, "--dir", str(app_dir)],
                capture_output=True,
                text=True,
                check=False,
            )
            if res.returncode != 0:
                raise SystemExit(f"mo kit add {kit} failed:\n{res.stdout}\n{res.stderr}")

        cert_path, key_path = generate_self_signed_tls(data_dir)
        main_mo = app_dir / "main.mo"
        main_mo.write_text(build_arvo_main("v1"), encoding="utf-8")

        test_res = subprocess.run(
            [mo, "test", "--receipt", str(main_mo)],
            cwd=app_dir,
            capture_output=True,
            text=True,
            check=False,
        )
        if test_res.returncode != 0:
            raise SystemExit(f"Arvo zero-socket mo test failed:\n{test_res.stdout}\n{test_res.stderr}")
        print("arvo-pressure: mo kit add + zero-socket WebTest + --receipt passed")

        env = os.environ.copy()
        env["ARVO_DB"] = "arvo.sqlite"
        env["ARVO_TLS_CERT"] = cert_path.name
        env["ARVO_TLS_KEY"] = key_path.name
        env["ARVO_SESSION_KEY_HEX"] = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"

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
            "--unconfined",
        ]
        stop_evt = threading.Event()
        proc = subprocess.Popen(
            serve_cmd,
            cwd=app_dir,
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
        )
        try:
            port = wait_ready(ready_file, proc)
            st, _, oas_body = https_request(port, "GET", "/openapi.json")
            assert st == 200 and b'"openapi":"3.1' in oas_body, (st, oas_body[:200])
            st_docs, _, docs_body = https_request(port, "GET", "/docs")
            assert st_docs == 200 and b"Arvo Pressure" in docs_body, (st_docs, docs_body[:200])

            st_login, login_hdrs, login_body = https_request(
                port, "POST", "/login?email=ada@arvo.local"
            )
            assert st_login == 200, (st_login, login_body)
            cookies = parse_cookies(login_hdrs)
            cookie_hdr = "; ".join(f"{k}={v}" for k, v in cookies.items())
            csrf_token = json.loads(login_body.decode())["csrf"]

            st_unauth, _, _ = https_request(port, "GET", "/")
            assert st_unauth == 401, f"expected 401 unauth, got {st_unauth}"
            st_nocsrf, _, _ = https_request(
                port,
                "POST",
                "/notes",
                headers={"Cookie": cookie_hdr, "Content-Type": "application/json"},
                body=b'{"title":"blocked"}',
            )
            assert st_nocsrf == 403, f"expected 403 without CSRF, got {st_nocsrf}"

            lock = threading.Lock()
            counters = {
                "http_ok": 0,
                "http_err": 0,
                "notes_created": 0,
                "sse_ok": 0,
                "sse_err": 0,
                "ws_ok": 0,
                "ws_err": 0,
            }
            latencies_ms: list[float] = []
            errors: list[str] = []
            versions_seen: set[str] = set()
            sse_versions: set[str] = set()
            ws_versions: set[str] = set()

            def http_worker(wid: int) -> None:
                seq = 0
                while not stop_evt.is_set():
                    seq += 1
                    t0 = time.perf_counter()
                    try:
                        if seq % 3 == 0:
                            st_c, _, body_c = https_request(
                                port,
                                "POST",
                                "/notes",
                                headers={
                                    "Cookie": cookie_hdr,
                                    "X-XSRF-TOKEN": csrf_token,
                                    "Content-Type": "application/json",
                                },
                                body=json.dumps({"title": f"note-{wid}-{seq}"}).encode(),
                            )
                            if st_c == 201:
                                with lock:
                                    counters["http_ok"] += 1
                                    counters["notes_created"] += 1
                                    latencies_ms.append((time.perf_counter() - t0) * 1000.0)
                            else:
                                with lock:
                                    counters["http_err"] += 1
                                    if len(errors) < 20:
                                        errors.append(f"POST /notes -> {st_c}: {body_c[:120]!r}")
                        elif seq % 3 == 1:
                            st_h, _, body_h = https_request(port, "GET", "/health")
                            if st_h == 200:
                                ver = json.loads(body_h.decode())["version"]
                                with lock:
                                    counters["http_ok"] += 1
                                    versions_seen.add(ver)
                                    latencies_ms.append((time.perf_counter() - t0) * 1000.0)
                            else:
                                with lock:
                                    counters["http_err"] += 1
                                    if len(errors) < 20:
                                        errors.append(f"GET /health -> {st_h}")
                        else:
                            st_i, _, _ = https_request(
                                port,
                                "GET",
                                "/",
                                headers={"Cookie": cookie_hdr, "X-Inertia": "true"},
                            )
                            if st_i == 200:
                                with lock:
                                    counters["http_ok"] += 1
                                    latencies_ms.append((time.perf_counter() - t0) * 1000.0)
                            else:
                                with lock:
                                    counters["http_err"] += 1
                                    if len(errors) < 20:
                                        errors.append(f"GET / -> {st_i}")
                    except Exception as exc:
                        with lock:
                            counters["http_err"] += 1
                            if len(errors) < 20:
                                errors.append(f"http exc: {exc}")
                    time.sleep(0.015)

            def realtime_worker() -> None:
                seq = 0
                while not stop_evt.is_set():
                    seq += 1
                    try:
                        st_s, sse_text = https_sse_check(port)
                        data = [line.removeprefix("data: live-") for line in sse_text.splitlines()
                                if line.startswith("data: live-")]
                        if st_s == 200 and "event: ping" in sse_text.splitlines() and len(data) == 1:
                            with lock:
                                sse_versions.add(data[0])
                                counters["sse_ok"] += 1
                        else:
                            with lock:
                                counters["sse_err"] += 1
                                if len(errors) < 20:
                                    errors.append(f"SSE bad: {st_s} {sse_text[:100]!r}")
                    except Exception as exc:
                        with lock:
                            counters["sse_err"] += 1
                            if len(errors) < 20:
                                errors.append(f"SSE exc: {exc}")
                    try:
                        reply = https_ws_echo(port, f"ping-{seq}")
                        version, _, echo = reply.partition(":")
                        if echo == f"ping-{seq}" and version.startswith("v"):
                            with lock:
                                ws_versions.add(version)
                                counters["ws_ok"] += 1
                        else:
                            with lock:
                                counters["ws_err"] += 1
                                if len(errors) < 20:
                                    errors.append(f"WS bad reply: {reply!r}")
                    except Exception as exc:
                        with lock:
                            counters["ws_err"] += 1
                            if len(errors) < 20:
                                errors.append(f"WS exc: {exc}")
                    time.sleep(0.05)

            threads = [threading.Thread(target=http_worker, args=(i,), daemon=True) for i in range(3)]
            threads.append(threading.Thread(target=realtime_worker, daemon=True))
            for t in threads:
                t.start()

            samples: list[dict[str, int]] = []
            soak_start = time.monotonic()
            soak_end = soak_start + max(args.soak_seconds, 6)
            push_interval = max(args.soak_seconds, 6) / (args.pushes + 1)
            next_push_at = soak_start + push_interval
            next_sample_at = soak_start
            current_gen = 1
            pushed_versions: list[str] = ["v1"]

            while time.monotonic() < soak_end:
                now = time.monotonic()
                if now >= next_sample_at:
                    samples.append(sample_proc(proc.pid))
                    next_sample_at = now + min(30.0, max(2.0, args.soak_seconds / 10.0))
                if current_gen <= args.pushes and now >= next_push_at:
                    current_gen += 1
                    ver = f"v{current_gen}"
                    cand_dir = root / f"cand-{ver}"
                    cand_dir.mkdir(exist_ok=True)
                    for item in app_dir.iterdir():
                        if item.suffix == ".mo" and item.name != "main.mo":
                            (cand_dir / item.name).write_bytes(item.read_bytes())
                    cand_main = cand_dir / "main.mo"
                    cand_main.write_text(build_arvo_main(ver), encoding="utf-8")
                    push_res = subprocess.run(
                        [
                            mo,
                            "push",
                            str(cand_main),
                            "--admin-socket",
                            str(admin_sock),
                        ],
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
                    pushed_versions.append(ver)
                    next_push_at = soak_start + push_interval * current_gen
                time.sleep(0.2)

            stop_evt.set()
            for t in threads:
                t.join(timeout=10.0)

            assert all(not t.is_alive() for t in threads)
            samples.append(sample_proc(proc.pid))

            deadline_jobs = time.monotonic() + 15.0
            final_jobs = {}
            while time.monotonic() < deadline_jobs:
                st_j, _, body_j = https_request(port, "GET", "/jobs")
                assert st_j == 200
                final_jobs = json.loads(body_j.decode())
                if final_jobs["pending"] == 0:
                    break
                time.sleep(0.1)

            st_st, _, body_st = https_request(port, "GET", "/stats")
            assert st_st == 200, (st_st, body_st)
            final_stats = json.loads(body_st.decode())

            rss_vals = [s["rss_kb"] for s in samples if s["rss_kb"] > 0]
            fd_vals = [s["fd_count"] for s in samples if s["fd_count"] > 0]
            metrics = {
                "soak_seconds": round(time.monotonic() - soak_start, 2),
                "schedulers": args.schedulers,
                "requested_pushes": args.pushes,
                "pushed_versions": pushed_versions,
                "sse_versions": sorted(sse_versions),
                "ws_versions": sorted(ws_versions),
                "versions_observed": sorted(versions_seen),
                "counters": counters,
                "errors": errors,
                "latency_ms": {
                    "p50": percentile(latencies_ms, 0.50),
                    "p95": percentile(latencies_ms, 0.95),
                    "p99": percentile(latencies_ms, 0.99),
                },
                "final_stats": final_stats,
                "final_jobs": final_jobs,
                "rss_kb": {
                    "min": min(rss_vals) if rss_vals else 0,
                    "max": max(rss_vals) if rss_vals else 0,
                    "first": rss_vals[0] if rss_vals else 0,
                    "last": rss_vals[-1] if rss_vals else 0,
                },
                "fd_count": {
                    "min": min(fd_vals) if fd_vals else 0,
                    "max": max(fd_vals) if fd_vals else 0,
                },
                "samples": samples,
            }
            if args.metrics_out:
                pathlib.Path(args.metrics_out).write_text(json.dumps(metrics, indent=2))

            assert counters["http_err"] == 0, f"HTTP errors: {counters} {errors}"
            assert counters["sse_err"] == 0, f"SSE errors: {counters} {errors}"
            assert counters["ws_err"] == 0, f"WS errors: {counters} {errors}"
            assert counters["http_ok"] > 0 and counters["sse_ok"] > 0 and counters["ws_ok"] > 0
            expected = [f"v{n}" for n in range(1, args.pushes + 2)]
            assert pushed_versions == expected, ("incomplete push sequence", pushed_versions, expected)
            for protocol, observed in (("HTTP", versions_seen), ("SSE", sse_versions), ("WS", ws_versions)):
                assert observed == set(expected), (protocol, observed, expected)
            assert final_stats["version"] == pushed_versions[-1], final_stats
            assert final_stats["relay_ticks"] > 0 and final_stats["relay_ok"] == final_stats["relay_ticks"], (
                f"PubSub relay lost ticks across hot swap: {final_stats}"
            )
            assert final_stats["notes_count"] == counters["notes_created"], (
                final_stats,
                counters,
            )
            assert final_jobs["failed"] == 0 and final_jobs["pending"] == 0, final_jobs
            assert final_jobs["total"] == final_jobs["completed"] == counters["notes_created"], final_jobs
            assert final_stats["jobs_done"] == counters["notes_created"], (
                final_stats,
                counters,
            )
            print(
                f"arvo-pressure: PASS soak={metrics['soak_seconds']}s "
                f"pushes={len(pushed_versions)-1} http_ok={counters['http_ok']} "
                f"sse_ok={counters['sse_ok']} ws_ok={counters['ws_ok']} "
                f"jobs_done={final_stats['jobs_done']} relay_ok={final_stats['relay_ok']}/{final_stats['relay_ticks']} "
                f"rss_kb={metrics['rss_kb']['first']}->{metrics['rss_kb']['last']} "
                f"fds={metrics['fd_count']['min']}..{metrics['fd_count']['max']}"
            )
        finally:
            stop_evt.set()
            proc.terminate()
            try:
                proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=5)


if __name__ == "__main__":
    main()
