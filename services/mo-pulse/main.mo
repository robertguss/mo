## `mo-pulse` — Self-hosted error tracker, batched structured log sink with SQLite
## inverted full-text search, and HTTPS uptime monitor composing three in-process actors
## (`AlertDedup`, `BatchWriter`, and `UptimePinger`).
module Main
use Batch{BatchWriter, BufferedLog}
use Crypto
use Dedup{AlertDedup}
use Http
use HttpServer
use Json
use Pinger{UptimePinger, TargetHealth}
use Unicode16
use Web

struct ErrorEvent
  service_name: Text
  fingerprint: Text
  message: Text
end

struct ErrorReceipt
  fingerprint: Text
  alerted?: Bool
  occurrences: Int
end

struct FlushSummary
  flushed: Int
end

struct LogHit
  id: Int
  service_name: Text
  level: Text
  message: Text
end

struct MonitorRegistration
  name: Text
  url: Text
end

struct PulseOverview
  suppressed_alerts: Int
  pending_logs: Int
  targets: List(TargetHealth)
end

enum PulseApiError
  Unauthorized
  InvalidInput(reason: Text)
  UnknownMonitor(name: Text)
  PulseDbFailed(message: Text)
end

struct App
  sqlite: Sqlite
  dedup: AlertDedup
  batch: BatchWriter
  pinger: UptimePinger
  net: Network
  admin_token: Text
end

fn open_db(app: App) : Result(Sqlite.Database, PulseApiError)
  app.sqlite.open("pulse.sqlite").map_error(fn(e) PulseDbFailed(message: "#{e}") end)
end

fn pulse_error_status(err: PulseApiError) : Int
  case err
    Unauthorized: 401
    InvalidInput(reason: _): 400
    UnknownMonitor(name: _): 404
    PulseDbFailed(message: _): 500
  end
end

fn pulse_error_response(err: PulseApiError) : HttpServer.Response
  Web.domain_error(pulse_error_status(err), err)
end

fn require_pulse_auth(app: App, wctx: Web.Context, next: fn(App, Web.Context) : HttpServer.Response) : HttpServer
  .Response
  if app.admin_token.trim.empty?
    return pulse_error_response(Unauthorized)
  end
  case wctx.request.bearer_token
    Some(tok) if Crypto.constant_time_eq?(tok.bytes, app.admin_token.bytes): next(app, wctx)
    Some(_) | None: pulse_error_response(Unauthorized)
  end
end

fn build_router() : Web.Router(App)
  Web.new[App]().wrap(require_pulse_auth).post_json[App, ErrorEvent, ErrorReceipt, PulseApiError](
    "/errors",
    "Ingest an exception/error event with AlertDedup cooldown deduplication",
    fn(app, _wctx, ev)
      db = try open_db(app)
      post_error(app.dedup, db, ev)
    end,
    pulse_error_response
  ).post_json[App, BufferedLog, Int, PulseApiError](
    "/logs",
    "Buffer a structured log entry",
    fn(app, _wctx, entry) post_log(app.batch, entry) end,
    pulse_error_response
  ).post(
    "/logs/flush",
    fn(app, _wctx)
      db = case open_db(app)
        Ok(d): d
        Error(e): return pulse_error_response(e)
      end
      Web.json_result(post_flush_logs(app.batch, db), 200, pulse_error_response)
    end
  ).get(
    "/logs/search",
    fn(app, wctx)
      q = case Web.query_text(wctx, "q")
        Ok(v): v
        Error(e): return Web.param_error_response(e)
      end
      db = case open_db(app)
        Ok(d): d
        Error(e): return pulse_error_response(e)
      end
      Web.json_result(get_search_logs(db, q), 200, pulse_error_response)
    end
  ).post_json[App, MonitorRegistration, TargetHealth, PulseApiError](
    "/monitors",
    "Register an HTTPS uptime target",
    fn(app, _wctx, reg) post_monitor(app.pinger, reg) end,
    pulse_error_response
  ).post(
    "/monitors/:name/check",
    fn(app, wctx)
      name = case Web.path_param(wctx, "name")
        Ok(n): n
        Error(e): return Web.param_error_response(e)
      end
      Web.json_result(post_check_monitor(app.pinger, app.net, name), 200, pulse_error_response)
    end
  ).get_json[App, PulseOverview, PulseApiError](
    "/overview",
    "Return aggregated multi-actor operational overview",
    fn(app, _wctx) Ok(get_overview(app.dedup, app.batch, app.pinger)) end,
    pulse_error_response
  )
end

fn parse_allowed_hosts(raw: Text) : List(Text)
  raw.split(",").map(fn(s) s.trim end).filter(fn(s) not s.empty? end)
end

fn main(
  http: HttpServer,
  procs: Processes,
  sqlite: Sqlite,
  net: Network,
  env: Env,
  dedup: AlertDedup,
  batch: BatchWriter,
  pinger: UptimePinger
)
  host = env.get("MO_BIND") or "127.0.0.1"
  port = (env.get("MO_PORT") or "8104").to_int or 8104
  admin_token = env.get("MO_ADMIN_TOKEN") or ""
  restricted_net = net.allow_hosts(parse_allowed_hosts(env.get("MO_ALLOWED_HOSTS") or ""))
  listener = case HttpServer.listen(http, HttpServer.config(host, port))
    Ok(l): l
    Error(e): stop "could not listen: #{e}"
  end
  case Web.serve(
    build_router(),
    App(
      sqlite: sqlite,
      dedup: dedup,
      batch: batch,
      pinger: pinger,
      net: restricted_net,
      admin_token: admin_token
    ),
    listener,
    procs
  )
    Ok(_): Unit
    Error(e): stop "server error: #{e}"
  end
end

## Extracts lowercase alphanumeric/Unicode search tokens for inverted full-text indexing.
fn tokenize_search(text: Text) : List(Text)
  promise
    result.all?(fn(tok) not tok.empty? end)
  end

  examples
    tokenize_search("Sqlite WAL lock timeout!") == ["sqlite", "wal", "lock", "timeout"]
  end

  norm = Unicode16.lowercase(text)
  cleaned = Text.from_chars(
    norm.chars.map(fn(c) if Unicode16.letter?(c) or Unicode16.digit?(c): c else: ' ' end)
  )
  cleaned.words.unique
end

fn init_pulse_db(db: Sqlite.Database) : Result(Unit, PulseApiError)
  s1 = [
    "CREATE TABLE IF NOT EXISTS incidents (",
    "  fingerprint TEXT PRIMARY KEY,",
    "  service_name TEXT NOT NULL,",
    "  message TEXT NOT NULL,",
    "  occurrences INT NOT NULL",
    ")"
  ].join("")
  s2 = [
    "CREATE TABLE IF NOT EXISTS logs (",
    "  id INTEGER PRIMARY KEY AUTOINCREMENT,",
    "  service_name TEXT NOT NULL,",
    "  level TEXT NOT NULL,",
    "  message TEXT NOT NULL",
    ")"
  ].join("")
  s3 = [
    "CREATE TABLE IF NOT EXISTS log_tokens (",
    "  token TEXT NOT NULL,",
    "  log_id INT NOT NULL,",
    "  PRIMARY KEY (token, log_id)",
    ")"
  ].join("")
  try db.run(s1, []).map_error(fn(e) PulseDbFailed(message: "#{e}") end)
  try db.run(s2, []).map_error(fn(e) PulseDbFailed(message: "#{e}") end)
  db.run(s3, []).map_error(fn(e) PulseDbFailed(message: "#{e}") end)
end

fn cell_str(row: List(Sqlite.Value), idx: Int) : Text
  if row.get(idx) is Some(Sqlite.String(s)): s else: ""
end

fn cell_int(row: List(Sqlite.Value), idx: Int) : Int
  if row.get(idx) is Some(Sqlite.Integer(n)): n else: 0
end

## Ingests an exception/error event with AlertDedup actor cooldown deduplication.
fn post_error(dedup: AlertDedup, db: Sqlite.Database, ev: ErrorEvent) : Result(
  ErrorReceipt,
  PulseApiError
)
  return Error(InvalidInput(reason: "fingerprint required")) if ev.fingerprint.trim.empty?
  try init_pulse_db(db)
  outcome = dedup.observe_fingerprint(ev.fingerprint.trim)
  try db.run(
    [
      "INSERT INTO incidents (fingerprint, service_name, message, occurrences) ",
      "VALUES (?, ?, ?, ?) ",
      "ON CONFLICT(fingerprint) DO UPDATE SET occurrences = excluded.occurrences, message = excluded.message"
    ].join(""),
    [
      Sqlite.String(ev.fingerprint.trim),
      Sqlite.String(ev.service_name),
      Sqlite.String(ev.message),
      Sqlite.Integer(outcome.occurrences)
    ]
  ).map_error(fn(e) PulseDbFailed(message: "#{e}") end)
  Ok(
    ErrorReceipt(
      fingerprint: ev.fingerprint.trim,
      alerted?: outcome.alert_now?,
      occurrences: outcome.occurrences
    )
  )
end

## Buffers a structured log entry in BatchWriter actor memory.
fn post_log(batch: BatchWriter, entry: BufferedLog) : Result(Int, PulseApiError)
  return Error(InvalidInput(reason: "message required")) if entry.message.trim.empty?
  Ok(batch.enqueue_log(entry))
end

## Flushes buffered logs from BatchWriter into SQLite and indexes search tokens.
fn post_flush_logs(batch: BatchWriter, db: Sqlite.Database) : Result(FlushSummary, PulseApiError)
  try init_pulse_db(db)
  drained = batch.drain_logs
  Sqlite.transaction(
    db,
    fn(tx)
      for entry in drained
        inserted = try tx.execute(
          "INSERT INTO logs (service_name, level, message) VALUES (?, ?, ?)",
          [
            Sqlite.String(entry.service_name),
            Sqlite.String(entry.level),
            Sqlite.String(entry.message)
          ]
        ).map_error(fn(e) PulseDbFailed(message: "#{e}") end)
        log_id = inserted.last_insert_rowid
        for tok in tokenize_search("#{entry.service_name} #{entry.level} #{entry.message}")
          try tx.run(
            "INSERT INTO log_tokens (token, log_id) VALUES (?, ?) ON CONFLICT(token, log_id) DO NOTHING",
            [Sqlite.String(tok), Sqlite.Integer(log_id)]
          ).map_error(fn(e) PulseDbFailed(message: "#{e}") end)
        end
      end
      Ok(FlushSummary(flushed: drained.size))
    end,
    fn(e) PulseDbFailed(message: "#{e}") end
  )
end

## Searches indexed logs across all query terms using the inverted token index.
fn get_search_logs(db: Sqlite.Database, q: Text) : Result(List(LogHit), PulseApiError)
  try init_pulse_db(db)
  terms = tokenize_search(q)
  return Ok([]) if terms.empty?
  first_term = terms.first or ""
  rows = try db.query(
    [
      "SELECT l.id, l.service_name, l.level, l.message ",
      "FROM logs l JOIN log_tokens t ON l.id = t.log_id ",
      "WHERE t.token = ? ORDER BY l.id DESC"
    ].join(""),
    [Sqlite.String(first_term)]
  ).map_error(fn(e) PulseDbFailed(message: "#{e}") end)
  extra_terms = terms.drop(1)
  hits = rows.rows.map(fn(r)
    LogHit(
      id: cell_int(r, 0),
      service_name: cell_str(r, 1),
      level: cell_str(r, 2),
      message: cell_str(r, 3)
    )
  end).filter(fn(h)
    doc_toks = tokenize_search("#{h.service_name} #{h.level} #{h.message}")
    extra_terms.all?(fn(t) doc_toks.contains?(t) end)
  end)
  Ok(hits)
end

## Registers an HTTPS endpoint with UptimePinger.
fn post_monitor(pinger: UptimePinger, reg: MonitorRegistration) : Result(
  TargetHealth,
  PulseApiError
)
  return Error(InvalidInput(reason: "name and url required")) if reg.name.trim.empty? or
    reg.url.trim.empty?
  Ok(pinger.register_target(reg.name.trim, reg.url.trim))
end

## Executes an active HTTPS health probe and updates UptimePinger state.
fn post_check_monitor(pinger: UptimePinger, net: Network, name: Text) : Result(
  TargetHealth,
  PulseApiError
)
  target = try pinger.all_targets.find(fn(t) t.name == name end).or_fail(UnknownMonitor(name: name))
  healthy = case Http.get(target.url).send(net)
    Ok(resp): resp.ok?
    Error(_): false
  end
  case pinger.record_probe(name, healthy)
    Some(updated): Ok(updated)
    None: Error(UnknownMonitor(name: name))
  end
end

## Aggregated multi-actor operational overview.
fn get_overview(dedup: AlertDedup, batch: BatchWriter, pinger: UptimePinger) : PulseOverview
  PulseOverview(
    suppressed_alerts: dedup.suppressed_total,
    pending_logs: batch.pending_count,
    targets: pinger.all_targets
  )
end

test "three-actor composition: alert dedup, batched log search, and HTTPS uptime probing"
  sqlite = Sqlite.in_memory()
  dedup = Actor.start(AlertDedup)
  batch = Actor.start(BatchWriter)
  pinger = Actor.start(UptimePinger)
  router = build_router()
  tok = "pulse-admin-tok"
  app = App(
    sqlite: sqlite,
    dedup: dedup,
    batch: batch,
    pinger: pinger,
    net: Network.fake({}),
    admin_token: tok
  )

  assert Web.handle(router, app, HttpServer.get("/overview")).status == 401

  e1 = Web.handle(
    router,
    app,
    HttpServer.post("/errors").with_bearer(tok).with_json(
      ErrorEvent(service_name: "billing", fingerprint: "E_STRIPE_TIMEOUT", message: "timeout 30s")
    )
  )
  assert Json.decode[ErrorReceipt](e1.body_text or "") ==
    Ok(ErrorReceipt(fingerprint: "E_STRIPE_TIMEOUT", alerted?: true, occurrences: 1))

  e2 = Web.handle(
    router,
    app,
    HttpServer.post("/errors").with_bearer(tok).with_json(
      ErrorEvent(service_name: "billing", fingerprint: "E_STRIPE_TIMEOUT", message: "timeout 30s")
    )
  )
  assert Json.decode[ErrorReceipt](e2.body_text or "") ==
    Ok(ErrorReceipt(fingerprint: "E_STRIPE_TIMEOUT", alerted?: false, occurrences: 2))

  assert Web.handle(
    router,
    app,
    HttpServer.post("/logs").with_bearer(tok).with_json(
      BufferedLog(
        service_name: "auth",
        level: "error",
        message: "JWT signature expired for user 42"
      )
    )
  ).status ==
    200
  assert Web.handle(
    router,
    app,
    HttpServer.post("/logs").with_bearer(tok).with_json(
      BufferedLog(service_name: "worker", level: "info", message: "Snapshot checkpoint finished")
    )
  ).status ==
    200

  flush_resp = Web.handle(router, app, HttpServer.post("/logs/flush").with_bearer(tok))
  assert Json.decode[FlushSummary](flush_resp.body_text or "") == Ok(FlushSummary(flushed: 2))

  search_resp = Web.handle(
    router,
    app,
    HttpServer.get("/logs/search").with_bearer(tok).with_query("q", "expired JWT")
  )
  assert Json.decode[List(LogHit)](search_resp.body_text or "") ==
    Ok([
      LogHit(
        id: 1,
        service_name: "auth",
        level: "error",
        message: "JWT signature expired for user 42"
      )
    ])

  assert Web.handle(
    router,
    app,
    HttpServer.post("/monitors").with_bearer(tok).with_json(
      MonitorRegistration(name: "prod-api", url: "https://api.mo.dev/health")
    )
  ).status ==
    200

  probe_req = Http.get("https://api.mo.dev/health")
  net_down = Network.fake(Http.replies([(probe_req, Http.reply(503, "unavailable"))])).allow_hosts([
    "api.mo.dev"
  ])
  chk_resp = Web.handle(
    router,
    App(sqlite: sqlite, dedup: dedup, batch: batch, pinger: pinger, net: net_down, admin_token: tok),
    HttpServer.post("/monitors/prod-api/check").with_bearer(tok)
  )
  assert Json.decode[TargetHealth](chk_resp.body_text or "") is Ok(th)
  assert not th.up? and th.consecutive_failures == 1

  ov_resp = Web.handle(router, app, HttpServer.get("/overview").with_bearer(tok))
  assert Json.decode[PulseOverview](ov_resp.body_text or "") is Ok(ov)
  assert ov.suppressed_alerts == 1 and ov.pending_logs == 0 and ov.targets.size == 1
end
