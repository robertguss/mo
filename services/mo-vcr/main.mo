## `mo-vcr` — Recording HTTPS proxy, deterministic cassette replay server, chaos injection
## `actor`, and SQLite payload drift inspector.
module Main
use Crypto
use Http
use HttpServer
use Json
use Web

enum VcrMode
  Record
  Replay
end

struct ChaosState
  mode: VcrMode
  cassette: Text
  failure_every: Int
  total_requests: Int
  injected_429s: Int
end

struct ChaosDecision
  mode: VcrMode
  cassette: Text
  inject_429?: Bool
end

struct VcrStats
  mode: VcrMode
  cassette: Text
  failure_every: Int
  total_requests: Int
  injected_429s: Int
end

struct ModeConfig
  mode: VcrMode
  cassette: Text
  failure_every: Int
end

struct ProxyRequest
  method: Text
  url: Text
  body: Option(Text)
end

struct ProxyResult
  source: Text
  upstream_status: Int
  body: Text
end

struct DriftReport
  cassette: Text
  url: Text
  snapshots: Int
  changed?: Bool
  added_lines: List(Text)
  removed_lines: List(Text)
end

enum VcrError
  Unauthorized
  ChaosRateLimited
  CassetteMiss(url: Text)
  BadConfig(reason: Text)
  UpstreamError(message: Text)
  StorageError(message: Text)
end

durable actor ChaosController
  state ChaosState = ChaosState(
    mode: Record,
    cassette: "default",
    failure_every: 0,
    total_requests: 0,
    injected_429s: 0
  )
  calls configure_vcr, next_decision, current_stats
  every 1.minute clear_chaos_window

  promise
    after.total_requests >= 0 and after.injected_429s >= 0
    after.failure_every >= 0
  end

  promise on next_decision
    after.total_requests >= before.total_requests
  end
end

fn configure_vcr(state: ChaosState, _now: Time, cfg: ModeConfig) : Result(
  (ChaosState, VcrStats),
  VcrError
)
  return Error(BadConfig(reason: "cassette name cannot be empty")) if cfg.cassette.trim.empty?
  return Error(BadConfig(reason: "failure_every must be >= 0")) if cfg.failure_every < 0
  next = ChaosState(
    mode: cfg.mode,
    cassette: cfg.cassette.trim,
    failure_every: cfg.failure_every,
    total_requests: state.total_requests,
    injected_429s: state.injected_429s
  )
  Ok((next, to_stats(next)))
end

fn next_decision(state: ChaosState, _now: Time) : (ChaosState, ChaosDecision)
  next_total = state.total_requests.saturating_add(1)
  inject = state.failure_every > 0 and next_total % state.failure_every == 0
  next_429s = if inject: state.injected_429s.saturating_add(1) else: state.injected_429s
  next = ChaosState(
    mode: state.mode,
    cassette: state.cassette,
    failure_every: state.failure_every,
    total_requests: next_total,
    injected_429s: next_429s
  )
  (next, ChaosDecision(mode: state.mode, cassette: state.cassette, inject_429?: inject))
end

fn current_stats(state: ChaosState, _now: Time) : VcrStats
  to_stats(state)
end

fn clear_chaos_window(state: ChaosState, _now: Time) : ChaosState
  ChaosState(
    mode: state.mode,
    cassette: state.cassette,
    failure_every: state.failure_every,
    total_requests: state.total_requests,
    injected_429s: 0
  )
end

fn to_stats(s: ChaosState) : VcrStats
  VcrStats(
    mode: s.mode,
    cassette: s.cassette,
    failure_every: s.failure_every,
    total_requests: s.total_requests,
    injected_429s: s.injected_429s
  )
end

struct App
  sqlite: Sqlite
  chaos: ChaosController
  net: Network
  admin_token: Text
end

fn open_db(app: App) : Result(Sqlite.Database, VcrError)
  app.sqlite.open("vcr.sqlite").map_error(fn(e) StorageError(message: "#{e}") end)
end

fn vcr_error_status(err: VcrError) : Int
  case err
    Unauthorized: 401
    ChaosRateLimited: 429
    CassetteMiss(url: _): 404
    BadConfig(reason: _): 400
    UpstreamError(message: _): 502
    StorageError(message: _): 500
  end
end

fn vcr_error_response(err: VcrError) : HttpServer.Response
  Web.domain_error(vcr_error_status(err), err)
end

fn verify_vcr_auth(req: HttpServer.Request, admin_token: Text) : Result(Unit, VcrError)
  return Error(Unauthorized) if admin_token.trim.empty?
  tok = try req.bearer_token.or_fail(Unauthorized)
  return Error(Unauthorized) if not Crypto.constant_time_eq?(tok.bytes, admin_token.bytes)
  Ok(Unit)
end

fn require_vcr_auth(app: App, wctx: Web.Context, next: fn(App, Web.Context) : HttpServer.Response) : HttpServer
  .Response
  case verify_vcr_auth(wctx.request, app.admin_token)
    Ok(_): next(app, wctx)
    Error(e): vcr_error_response(e)
  end
end

fn build_router() : Web.Router(App)
  Web.new[App]().wrap(require_vcr_auth).post_json[App, ModeConfig, VcrStats, VcrError](
    "/vcr/mode",
    "Configure cassette name, record/replay mode, and chaos rate",
    fn(app, _wctx, cfg) post_mode(app.chaos, cfg) end,
    vcr_error_response
  ).post_json[App, ProxyRequest, ProxyResult, VcrError](
    "/vcr/proxy",
    "Proxy HTTP request in Record mode or replay from SQLite",
    fn(app, _wctx, req)
      db = try open_db(app)
      post_proxy(app.chaos, db, app.net, req)
    end,
    vcr_error_response
  ).get(
    "/vcr/diff/:cassette",
    fn(app, wctx)
      cassette = case Web.path_param(wctx, "cassette")
        Ok(c): c
        Error(e): return Web.param_error_response(e)
      end
      url = case Web.query_text(wctx, "url")
        Ok(u): u
        Error(e): return Web.param_error_response(e)
      end
      db = case open_db(app)
        Ok(d): d
        Error(e): return vcr_error_response(e)
      end
      Web.json_result(get_diff(db, cassette, url), 200, vcr_error_response)
    end
  ).get_json[App, VcrStats, VcrError](
    "/vcr/stats",
    "Inspect current VCR mode and chaos telemetry",
    fn(app, _wctx) Ok(get_vcr_stats(app.chaos)) end,
    vcr_error_response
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
  chaos: ChaosController
)
  host = env.get("MO_BIND") or "127.0.0.1"
  port = (env.get("MO_PORT") or "8101").to_int or 8101
  admin_token = env.get("MO_ADMIN_TOKEN") or ""
  restricted_net = net.allow_hosts(parse_allowed_hosts(env.get("MO_ALLOWED_HOSTS") or ""))
  listener = case HttpServer.listen(http, HttpServer.config(host, port))
    Ok(l): l
    Error(e): stop "could not listen: #{e}"
  end
  case Web.serve(
    build_router(),
    App(sqlite: sqlite, chaos: chaos, net: restricted_net, admin_token: admin_token),
    listener,
    procs
  )
    Ok(_): Unit
    Error(e): stop "server error: #{e}"
  end
end

fn init_vcr_db(db: Sqlite.Database) : Result(Unit, VcrError)
  sql = [
    "CREATE TABLE IF NOT EXISTS vcr_entries (",
    "  id INTEGER PRIMARY KEY AUTOINCREMENT,",
    "  cassette TEXT NOT NULL,",
    "  method TEXT NOT NULL,",
    "  url TEXT NOT NULL,",
    "  req_body TEXT NOT NULL,",
    "  status INT NOT NULL,",
    "  resp_body TEXT NOT NULL",
    ")"
  ].join("")
  db.run(sql, []).map_error(fn(e) StorageError(message: "#{e}") end)
end

fn cell_str(row: List(Sqlite.Value), idx: Int) : Text
  if row.get(idx) is Some(Sqlite.String(s)): s else: ""
end

struct CassetteReply
  status: Int
  resp_body: Text
end

fn normalize_payload(raw: Text) : Text
  case Json.parse(raw)
    Ok(doc): doc.pretty
    Error(_): raw
  end
end

## Configures cassette name, record/replay mode, and deterministic 429 chaos rate.
fn post_mode(chaos: ChaosController, cfg: ModeConfig) : Result(VcrStats, VcrError)
  chaos.configure_vcr(cfg)
end

## Proxies an HTTP request in Record mode or replays from SQLite in Replay mode.
fn post_proxy(chaos: ChaosController, db: Sqlite.Database, net: Network, req: ProxyRequest) : Result(
  ProxyResult,
  VcrError
)
  try init_vcr_db(db)
  decision = chaos.next_decision
  return Error(ChaosRateLimited) if decision.inject_429?

  method = req.method.trim.ascii_uppercase
  req_body = req.body or ""

  case decision.mode
    Replay:
      rows = try db.query(
        [
          "SELECT status, resp_body FROM vcr_entries ",
          "WHERE cassette = ? AND method = ? AND url = ? AND req_body = ? ",
          "ORDER BY id DESC LIMIT 1"
        ].join(""),
        [
          Sqlite.String(decision.cassette),
          Sqlite.String(method),
          Sqlite.String(req.url),
          Sqlite.String(req_body)
        ]
      ).map_error(fn(e) StorageError(message: "#{e}") end)
      cached = try Sqlite.decode_optional[CassetteReply](rows).map_error(
        fn(e) StorageError(message: "#{e}") end
      )
      reply = try cached.or_fail(CassetteMiss(url: req.url))
      Ok(ProxyResult(source: "cassette", upstream_status: reply.status, body: reply.resp_body))
    Record:
      base = Http.request(method, req.url)
      built = if req_body.empty?: base else: base.text(req_body)
      resp = try built.send(net).map_error(fn(e) UpstreamError(message: "#{e}") end)
      body_txt = resp.text or ""
      try db.run(
        [
          "INSERT INTO vcr_entries (cassette, method, url, req_body, status, resp_body) ",
          "VALUES (?, ?, ?, ?, ?, ?)"
        ].join(""),
        [
          Sqlite.String(decision.cassette),
          Sqlite.String(method),
          Sqlite.String(req.url),
          Sqlite.String(req_body),
          Sqlite.Integer(resp.status),
          Sqlite.String(body_txt)
        ]
      ).map_error(fn(e) StorageError(message: "#{e}") end)
      Ok(ProxyResult(source: "live", upstream_status: resp.status, body: body_txt))
  end
end

## Inspects payload drift across the two latest recorded snapshots for a URL.
fn get_diff(db: Sqlite.Database, cassette: Text, url: Text) : Result(DriftReport, VcrError)
  try init_vcr_db(db)
  rows = try db.query(
    "SELECT resp_body FROM vcr_entries WHERE cassette = ? AND url = ? ORDER BY id DESC LIMIT 2",
    [Sqlite.String(cassette), Sqlite.String(url)]
  ).map_error(fn(e) StorageError(message: "#{e}") end)
  return Error(CassetteMiss(url: url)) if rows.rows.empty?
  newest = normalize_payload(cell_str(rows.rows.first or [], 0))
  if rows.rows.size < 2
    return Ok(
      DriftReport(
        cassette: cassette,
        url: url,
        snapshots: 1,
        changed?: false,
        added_lines: [],
        removed_lines: []
      )
    )
  end
  older = normalize_payload(cell_str(rows.rows.get(1) or [], 0))
  old_set = older.lines.to_set
  new_set = newest.lines.to_set
  added = newest.lines.filter(fn(l) not old_set.has?(l) end)
  removed = older.lines.filter(fn(l) not new_set.has?(l) end)
  Ok(
    DriftReport(
      cassette: cassette,
      url: url,
      snapshots: 2,
      changed?: newest != older,
      added_lines: added,
      removed_lines: removed
    )
  )
end

## Returns current VCR mode and chaos telemetry.
fn get_vcr_stats(chaos: ChaosController) : VcrStats
  chaos.current_stats
end

test "record, offline cassette replay, deterministic 429 chaos, and payload drift diff"
  sqlite = Sqlite.in_memory()
  chaos = Actor.start(ChaosController)
  router = build_router()
  tok = "vcr-admin-tok"
  target_url = "https://api.stripe.example/v1/charges"
  up_req = Http.get(target_url)

  net_v1 = Network.fake(
    Http.replies([(up_req, Http.reply(200, "{\"id\":\"ch_1\",\"amount\":1000}"))])
  ).allow_hosts(["api.stripe.example"])
  app_empty = App(sqlite: sqlite, chaos: chaos, net: Network.fake({}), admin_token: tok)

  assert Web.handle(
    router,
    app_empty,
    HttpServer.post("/vcr/proxy").with_json(
      ProxyRequest(method: "GET", url: target_url, body: None)
    )
  ).status ==
    401

  assert Web.handle(
    router,
    app_empty,
    HttpServer.post("/vcr/mode").with_bearer(tok).with_json(
      ModeConfig(mode: Record, cassette: "stripe", failure_every: 0)
    )
  ).status ==
    200

  ssrf = Web.handle(
    router,
    App(sqlite: sqlite, chaos: chaos, net: net_v1, admin_token: tok),
    HttpServer.post("/vcr/proxy").with_bearer(tok).with_json(
      ProxyRequest(method: "GET", url: "http://169.254.169.254/latest/meta-data", body: None)
    )
  )
  assert ssrf.status == 502

  rec1 = Web.handle(
    router,
    App(sqlite: sqlite, chaos: chaos, net: net_v1, admin_token: tok),
    HttpServer.post("/vcr/proxy").with_bearer(tok).with_json(
      ProxyRequest(method: "GET", url: target_url, body: None)
    )
  )
  assert rec1.status == 200
  assert Json.decode[ProxyResult](rec1.body_text or "") ==
    Ok(ProxyResult(source: "live", upstream_status: 200, body: "{\"id\":\"ch_1\",\"amount\":1000}"))

  assert Web.handle(
    router,
    app_empty,
    HttpServer.post("/vcr/mode").with_bearer(tok).with_json(
      ModeConfig(mode: Replay, cassette: "stripe", failure_every: 2)
    )
  ).status ==
    200

  replay_ok = Web.handle(
    router,
    app_empty,
    HttpServer.post("/vcr/proxy").with_bearer(tok).with_json(
      ProxyRequest(method: "GET", url: target_url, body: None)
    )
  )
  assert replay_ok.status == 200
  assert Json.decode[ProxyResult](replay_ok.body_text or "") ==
    Ok(
      ProxyResult(
        source: "cassette",
        upstream_status: 200,
        body: "{\"id\":\"ch_1\",\"amount\":1000}"
      )
    )

  chaos_hit = Web.handle(
    router,
    app_empty,
    HttpServer.post("/vcr/proxy").with_bearer(tok).with_json(
      ProxyRequest(method: "GET", url: target_url, body: None)
    )
  )
  assert chaos_hit.status == 429

  assert Web.handle(
    router,
    app_empty,
    HttpServer.post("/vcr/mode").with_bearer(tok).with_json(
      ModeConfig(mode: Record, cassette: "stripe", failure_every: 0)
    )
  ).status ==
    200

  net_v2 = Network.fake(
    Http.replies([
      (up_req, Http.reply(200, "{\"id\":\"ch_1\",\"amount\":1250,\"currency\":\"usd\"}"))
    ])
  ).allow_hosts(["api.stripe.example"])
  assert Web.handle(
    router,
    App(sqlite: sqlite, chaos: chaos, net: net_v2, admin_token: tok),
    HttpServer.post("/vcr/proxy").with_bearer(tok).with_json(
      ProxyRequest(method: "GET", url: target_url, body: None)
    )
  ).status ==
    200

  diff_resp = Web.handle(
    router,
    app_empty,
    HttpServer.get("/vcr/diff/stripe").with_bearer(tok).with_query("url", target_url)
  )
  assert diff_resp.status == 200
  assert Json.decode[DriftReport](diff_resp.body_text or "") is Ok(report)
  assert report.changed? and report.snapshots == 2
  assert report.added_lines.any?(fn(l) l.contains?("currency") end)
end
