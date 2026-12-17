## `mo-gateway` — LLM proxy, prompt cache, SSE streaming server, and exact sub-cent
## 128-bit `Decimal` token budgeter powered by an in-process `Budget` `actor` and `Sqlite`.
module Main
use Crypto
use Http
use HttpServer
use Json
use Web

max_budget_usd = 1000000.0

struct KeyQuota
  key_id: Text
  limit_usd: Decimal
  spent_usd: Decimal
  rpm_limit: Int
  rpm_used: Int
end

struct BudgetState
  keys: Map(Text, KeyQuota)
  cache_hits: Int
end

struct ProvisionRequest
  key_id: Text
  token: Text
  limit_usd: Decimal
  rpm_limit: Int
end

struct ApiClient
  key_id: Text
end

struct ChatMessage
  role: Text
  content: Text
end

struct ChatRequest
  model: Text
  messages: List(ChatMessage)
  stream?: Bool
end

struct TokenUsage
  prompt_tokens: Int
  completion_tokens: Int
  cost_usd: Decimal
  cached?: Bool
end

struct ChatResponse
  id: Text
  model: Text
  content: Text
  usage: TokenUsage
end

struct GatewayUsage
  key_id: Text
  limit_usd: Decimal
  spent_usd: Decimal
  remaining_usd: Decimal
  rpm_limit: Int
  rpm_used: Int
  total_cache_hits: Int
end

enum GatewayError
  MissingAuth
  InvalidKey
  BudgetExceeded(remaining_usd: Decimal)
  RpmExceeded(rpm_limit: Int)
  InvalidQuota(reason: Text)
  ProviderFailed(message: Text)
  GatewayDbError(message: Text)
end

## Exact sub-cent token cost in USD using 128-bit Decimal ($3/1M input, $15/1M output).
fn compute_cost_usd(prompt_tokens: Int, completion_tokens: Int) : Decimal
  promise
    prompt_tokens >= 0 and completion_tokens >= 0 implies result >= 0.0
  end

  examples
    compute_cost_usd(100, 10) == 0.00045
    compute_cost_usd(0, 0) == 0.0
  end

  p = if prompt_tokens > 0 and prompt_tokens <= 100000000: prompt_tokens else: 0
  c = if completion_tokens > 0 and completion_tokens <= 100000000: completion_tokens else: 0
  in_cost = (p.to_decimal * 3.0) / 1000000.0
  out_cost = (c.to_decimal * 15.0) / 1000000.0
  (in_cost + out_cost).round(6)
end

durable actor Budget
  state BudgetState = BudgetState(keys: {}, cache_hits: 0)
  calls register_quota, admit_request, settle_spend, record_cache_hit, inspect_usage
  every 1.minute reset_rpm_windows

  promise
    after.cache_hits >= 0
  end

  promise on record_cache_hit
    after.cache_hits >= before.cache_hits
  end
end

fn register_quota(state: BudgetState, _now: Time, key_id: Text, limit_usd: Decimal, rpm_limit: Int) : Result(
  (BudgetState, KeyQuota),
  GatewayError
)
  trimmed = key_id.trim
  return Error(InvalidQuota(reason: "key_id cannot be empty")) if trimmed.empty?
  return Error(InvalidQuota(reason: "limit_usd out of range")) if limit_usd <= 0.0 or
    limit_usd > max_budget_usd
  return Error(InvalidQuota(reason: "rpm_limit must be >= 1")) if rpm_limit < 1 or
    rpm_limit > 100000
  (prev_spent, prev_rpm) = case state.keys.get(trimmed)
    Some(existing): (existing.spent_usd, existing.rpm_used)
    None: (0.0, 0)
  end
  q = KeyQuota(
    key_id: trimmed,
    limit_usd: limit_usd,
    spent_usd: prev_spent,
    rpm_limit: rpm_limit,
    rpm_used: prev_rpm
  )
  Ok((BudgetState(keys: state.keys.set(q.key_id, q), cache_hits: state.cache_hits), q))
end

fn admit_request(state: BudgetState, _now: Time, key_id: Text) : Result(
  (BudgetState, KeyQuota),
  GatewayError
)
  q = try state.keys.get(key_id).or_fail(InvalidKey)
  return Error(RpmExceeded(rpm_limit: q.rpm_limit)) if q.rpm_used >= q.rpm_limit
  remaining = if q.limit_usd > q.spent_usd: q.limit_usd - q.spent_usd else: 0.0
  return Error(BudgetExceeded(remaining_usd: remaining)) if remaining <= 0.0
  updated = KeyQuota(
    key_id: q.key_id,
    limit_usd: q.limit_usd,
    spent_usd: q.spent_usd,
    rpm_limit: q.rpm_limit,
    rpm_used: q.rpm_used.saturating_add(1)
  )
  Ok((BudgetState(keys: state.keys.set(key_id, updated), cache_hits: state.cache_hits), updated))
end

fn settle_spend(state: BudgetState, _now: Time, key_id: Text, cost_usd: Decimal) : Result(
  (BudgetState, KeyQuota),
  GatewayError
)
  q = try state.keys.get(key_id).or_fail(InvalidKey)
  delta = if cost_usd > 0.0 and cost_usd <= max_budget_usd: cost_usd else: 0.0
  next_spent = if q.spent_usd <= max_budget_usd: q.spent_usd + delta else: q.spent_usd
  updated = KeyQuota(
    key_id: q.key_id,
    limit_usd: q.limit_usd,
    spent_usd: next_spent,
    rpm_limit: q.rpm_limit,
    rpm_used: q.rpm_used
  )
  Ok((BudgetState(keys: state.keys.set(key_id, updated), cache_hits: state.cache_hits), updated))
end

fn record_cache_hit(state: BudgetState, _now: Time) : (BudgetState, Int)
  hits = state.cache_hits.saturating_add(1)
  (BudgetState(keys: state.keys, cache_hits: hits), hits)
end

fn inspect_usage(state: BudgetState, _now: Time, key_id: Text) : Result(GatewayUsage, GatewayError)
  q = try state.keys.get(key_id).or_fail(InvalidKey)
  rem = if q.limit_usd > q.spent_usd: q.limit_usd - q.spent_usd else: 0.0
  Ok(
    GatewayUsage(
      key_id: q.key_id,
      limit_usd: q.limit_usd,
      spent_usd: q.spent_usd,
      remaining_usd: rem,
      rpm_limit: q.rpm_limit,
      rpm_used: q.rpm_used,
      total_cache_hits: state.cache_hits
    )
  )
end

fn reset_rpm_windows(state: BudgetState, _now: Time) : BudgetState
  var next_keys = {}
  for (k, q) in state.keys.entries
    next_keys = next_keys.set(
      k,
      KeyQuota(
        key_id: q.key_id,
        limit_usd: q.limit_usd,
        spent_usd: q.spent_usd,
        rpm_limit: q.rpm_limit,
        rpm_used: 0
      )
    )
  end
  BudgetState(keys: next_keys, cache_hits: state.cache_hits)
end

struct App
  sqlite: Sqlite
  budget: Budget
  net: Network
  admin_token: Text
end

fn open_db(app: App) : Result(Sqlite.Database, GatewayError)
  app.sqlite.open("gateway.sqlite").map_error(fn(e) GatewayDbError(message: "#{e}") end)
end

fn gateway_error_status(err: GatewayError) : Int
  case err
    MissingAuth: 401
    InvalidKey: 403
    BudgetExceeded(remaining_usd: _): 429
    RpmExceeded(rpm_limit: _): 429
    InvalidQuota(reason: _): 400
    ProviderFailed(message: _): 502
    GatewayDbError(message: _): 500
  end
end

fn gateway_error_response(err: GatewayError) : HttpServer.Response
  Web.domain_error(gateway_error_status(err), err)
end

fn verify_admin(req: HttpServer.Request, admin_token: Text) : Result(Unit, GatewayError)
  return Error(MissingAuth) if admin_token.trim.empty?
  tok = try req.bearer_token.or_fail(MissingAuth)
  return Error(InvalidKey) if not Crypto.constant_time_eq?(tok.bytes, admin_token.bytes)
  Ok(Unit)
end

fn build_router() : Web.Router(App)
  Web.new[App]().post_json[App, ProvisionRequest, KeyQuota, GatewayError](
    "/admin/keys",
    "Provision an API key with USD budget and RPM caps",
    fn(app, wctx, req)
      try verify_admin(wctx.request, app.admin_token)
      db = try open_db(app)
      post_admin_key(db, app.budget, req)
    end,
    gateway_error_response
  ).post(
    "/v1/chat/completions",
    fn(app, wctx)
      db = case open_db(app)
        Ok(d): d
        Error(e): return gateway_error_response(e)
      end
      client = case authenticate_client(wctx.request, db)
        Ok(c): c
        Error(e): return gateway_error_response(e)
      end
      body = case Web.decode_json_body[ChatRequest](wctx.request)
        Ok(b): b
        Error(resp): return resp
      end
      case post_chat_completions(client, app.budget, db, app.net, body)
        Ok(resp): resp
        Error(e): gateway_error_response(e)
      end
    end
  ).get_json[App, GatewayUsage, GatewayError](
    "/v1/usage",
    "Inspect remaining USD budget, RPM usage, and cache hits",
    fn(app, wctx)
      db = try open_db(app)
      client = try authenticate_client(wctx.request, db)
      get_client_usage(client, app.budget)
    end,
    gateway_error_response
  )
end

fn parse_allowed_hosts(raw: Text) : List(Text)
  raw.split(",").map(fn(s) s.trim end).filter(fn(s) not s.empty? end)
end

fn main(http: HttpServer, procs: Processes, sqlite: Sqlite, net: Network, env: Env, budget: Budget)
  host = env.get("MO_BIND") or "127.0.0.1"
  port = (env.get("MO_PORT") or "8103").to_int or 8103
  admin_token = env.get("MO_ADMIN_TOKEN") or ""
  allowed = parse_allowed_hosts(env.get("MO_ALLOWED_HOSTS") or "llm.provider.example")
  restricted_net = net.allow_hosts(allowed)
  listener = case HttpServer.listen(http, HttpServer.config(host, port))
    Ok(l): l
    Error(e): stop "could not listen: #{e}"
  end
  case Web.serve(
    build_router(),
    App(sqlite: sqlite, budget: budget, net: restricted_net, admin_token: admin_token),
    listener,
    procs
  )
    Ok(_): Unit
    Error(e): stop "server error: #{e}"
  end
end

fn init_gateway_db(db: Sqlite.Database) : Result(Unit, GatewayError)
  s1 = [
    "CREATE TABLE IF NOT EXISTS api_keys (",
    "  token TEXT PRIMARY KEY,",
    "  key_id TEXT NOT NULL",
    ")"
  ].join("")
  s2 = [
    "CREATE TABLE IF NOT EXISTS prompt_cache (",
    "  cache_key TEXT PRIMARY KEY,",
    "  content TEXT NOT NULL,",
    "  prompt_tokens INT NOT NULL,",
    "  completion_tokens INT NOT NULL",
    ")"
  ].join("")
  s3 = [
    "CREATE TABLE IF NOT EXISTS telemetry (",
    "  id INTEGER PRIMARY KEY AUTOINCREMENT,",
    "  key_id TEXT NOT NULL,",
    "  model TEXT NOT NULL,",
    "  cached INT NOT NULL,",
    "  cost_usd TEXT NOT NULL",
    ")"
  ].join("")
  try db.run(s1, []).map_error(fn(e) GatewayDbError(message: "#{e}") end)
  try db.run(s2, []).map_error(fn(e) GatewayDbError(message: "#{e}") end)
  db.run(s3, []).map_error(fn(e) GatewayDbError(message: "#{e}") end)
end

struct CachedReply
  content: Text
  prompt_tokens: Int
  completion_tokens: Int
end

fn authenticate_client(req: HttpServer.Request, db: Sqlite.Database) : Result(
  ApiClient,
  GatewayError
)
  try init_gateway_db(db)
  tok = try req.bearer_token.or_fail(MissingAuth)
  return Error(InvalidKey) if tok.trim.empty?
  tok_hash = Crypto.sha256(tok.bytes).to_hex
  rows = try db.query("SELECT key_id FROM api_keys WHERE token = ?", [Sqlite.String(tok_hash)])
    .map_error(fn(e) GatewayDbError(message: "#{e}") end)
  client = try Sqlite.decode_optional[ApiClient](rows).map_error(
    fn(e) GatewayDbError(message: "#{e}") end
  )
  client.or_fail(InvalidKey)
end

## Provisions an API key with exact USD Decimal budget and RPM caps.
fn post_admin_key(db: Sqlite.Database, budget: Budget, req: ProvisionRequest) : Result(
  KeyQuota,
  GatewayError
)
  try init_gateway_db(db)
  tok = req.token.trim
  trimmed_key = req.key_id.trim
  return Error(InvalidQuota(reason: "token cannot be empty")) if tok.empty?
  return Error(InvalidQuota(reason: "key_id cannot be empty")) if trimmed_key.empty?
  tok_hash = Crypto.sha256(tok.bytes).to_hex
  existing_rows = try db.query(
    "SELECT key_id FROM api_keys WHERE token = ?",
    [Sqlite.String(tok_hash)]
  ).map_error(fn(e) GatewayDbError(message: "#{e}") end)
  existing = try Sqlite.decode_optional[ApiClient](existing_rows).map_error(
    fn(e) GatewayDbError(message: "#{e}") end
  )
  case existing
    Some(bound) if bound.key_id != trimmed_key: return Error(
      InvalidQuota(reason: "token already bound to another key_id")
    )
    Some(_) | None: Unit
  end
  quota = try budget.register_quota(trimmed_key, req.limit_usd, req.rpm_limit)
  try db.run(
    "INSERT INTO api_keys (token, key_id) VALUES (?, ?) ON CONFLICT(token) DO NOTHING",
    [Sqlite.String(tok_hash), Sqlite.String(quota.key_id)]
  ).map_error(fn(e) GatewayDbError(message: "#{e}") end)
  Ok(quota)
end

fn prompt_cache_key(model: Text, messages: List(ChatMessage)) : Text
  canonical = Json.Object({"model": Json.String(model), "messages": messages.to_json}).to_text
  Crypto.sha256(canonical.bytes).to_hex
end

## Proxies chat completions with SQLite prompt caching, exact Decimal accounting, and SSE streaming.
fn post_chat_completions(
  client: ApiClient,
  budget: Budget,
  db: Sqlite.Database,
  net: Network,
  body: ChatRequest
) : Result(HttpServer.Response, GatewayError)
  try init_gateway_db(db)
  _admitted = try budget.admit_request(client.key_id)
  ckey = prompt_cache_key(body.model, body.messages)

  cached_rows = try db.query(
    "SELECT content, prompt_tokens, completion_tokens FROM prompt_cache WHERE cache_key = ?",
    [Sqlite.String(ckey)]
  ).map_error(fn(e) GatewayDbError(message: "#{e}") end)

  cached = try Sqlite.decode_optional[CachedReply](cached_rows).map_error(
    fn(e) GatewayDbError(message: "#{e}") end
  )
  (reply_text, p_toks, c_toks, was_cached, cost) = case cached
    Some(r):
      _hits = budget.record_cache_hit
      (r.content, r.prompt_tokens, r.completion_tokens, true, 0.0)
    None:
      up_payload = Json.Object({"model": Json.String(body.model), "messages": body.messages.to_json})
      up_req = Http.post("https://llm.provider.example/v1/chat").json(up_payload)
      up_resp = try up_req.send(net).map_error(fn(e) ProviderFailed(message: "#{e}") end)
      return Error(ProviderFailed(message: "HTTP #{up_resp.status}")) if not up_resp.ok?
      doc = try up_resp.json.map_error(fn(e) ProviderFailed(message: "#{e}") end)
      txt = doc.text_at("content") or ""
      pt = doc.int_at("prompt_tokens") or 0
      ct = doc.int_at("completion_tokens") or 0
      usd = compute_cost_usd(pt, ct)
      _settled = try budget.settle_spend(client.key_id, usd)
      try db.run(
        [
          "INSERT INTO prompt_cache (cache_key, content, prompt_tokens, completion_tokens) ",
          "VALUES (?, ?, ?, ?) ON CONFLICT(cache_key) DO NOTHING"
        ].join(""),
        [Sqlite.String(ckey), Sqlite.String(txt), Sqlite.Integer(pt), Sqlite.Integer(ct)]
      ).map_error(fn(e) GatewayDbError(message: "#{e}") end)
      (txt, pt, ct, false, usd)
  end

  try db.run(
    "INSERT INTO telemetry (key_id, model, cached, cost_usd) VALUES (?, ?, ?, ?)",
    [
      Sqlite.String(client.key_id),
      Sqlite.String(body.model),
      Sqlite.Integer(if was_cached: 1 else: 0),
      Sqlite.String(cost.to_fixed(6))
    ]
  ).map_error(fn(e) GatewayDbError(message: "#{e}") end)

  chat_resp = ChatResponse(
    id: "chatcmpl-mo",
    model: body.model,
    content: reply_text,
    usage: TokenUsage(
      prompt_tokens: p_toks,
      completion_tokens: c_toks,
      cost_usd: cost,
      cached?: was_cached
    )
  )

  if body.stream?
    chunk = Json.encode(chat_resp)
    Ok(
      HttpServer.sse_response([
        HttpServer.SseEvent(event: Some("chunk"), id: None, data: chunk),
        HttpServer.SseEvent(event: None, id: None, data: "[DONE]")
      ])
    )
  else
    Ok(HttpServer.json_status(200, chat_resp))
  end
end

## Inspects remaining Decimal USD budget, RPM usage, and cache hits for the authenticated key.
fn get_client_usage(client: ApiClient, budget: Budget) : Result(GatewayUsage, GatewayError)
  case Actor.send(budget, Budget.inspect_usage, client.key_id)
    Ok(res): res
    Error(_): Error(GatewayDbError(message: "budget actor unavailable"))
  end
end

test "exact sub-cent Decimal accounting, prompt caching, SSE streaming, and 429 budget caps"
  sqlite = Sqlite.in_memory()
  budget = Actor.start(Budget)
  router = build_router()
  admin_tok = "gw-admin-secret"
  app_empty = App(sqlite: sqlite, budget: budget, net: Network.fake({}), admin_token: admin_tok)

  unauth_prov = Web.handle(
    router,
    app_empty,
    HttpServer.post("/admin/keys").with_json(
      ProvisionRequest(key_id: "team-alpha", token: "sk-mo-1", limit_usd: 0.0005, rpm_limit: 5)
    )
  )
  assert unauth_prov.status == 401

  bad_admin = Web.handle(
    router,
    app_empty,
    HttpServer.post("/admin/keys").with_bearer("wrong-admin").with_json(
      ProvisionRequest(key_id: "team-alpha", token: "sk-mo-1", limit_usd: 0.0005, rpm_limit: 5)
    )
  )
  assert bad_admin.status == 403

  prov = Web.handle(
    router,
    app_empty,
    HttpServer.post("/admin/keys").with_bearer(admin_tok).with_json(
      ProvisionRequest(key_id: "team-alpha", token: "sk-mo-1", limit_usd: 0.0005, rpm_limit: 5)
    )
  )
  assert prov.status == 200

  hijack = Web.handle(
    router,
    app_empty,
    HttpServer.post("/admin/keys").with_bearer(admin_tok).with_json(
      ProvisionRequest(key_id: "team-beta", token: "sk-mo-1", limit_usd: 100.0, rpm_limit: 5)
    )
  )
  assert hijack.status == 400

  assert prompt_cache_key("m", [ChatMessage(role: "a", content: "b|c:d")]) !=
    prompt_cache_key(
      "m",
      [ChatMessage(role: "a", content: "b"), ChatMessage(role: "c", content: "d")]
    )

  msgs = [ChatMessage(role: "user", content: "Explain BEAM actors")]
  up_payload = Json.Object({"model": Json.String("claude-sonnet"), "messages": msgs.to_json})
  up_req = Http.post("https://llm.provider.example/v1/chat").json(up_payload)
  up_body = "{\"content\":\"Isolated heaps!\",\"prompt_tokens\":100,\"completion_tokens\":10}"
  net = Network.fake(Http.replies([(up_req, Http.reply(200, up_body))]))

  miss_resp = Web.handle(
    router,
    App(sqlite: sqlite, budget: budget, net: net, admin_token: admin_tok),
    HttpServer.post("/v1/chat/completions").with_bearer("sk-mo-1").with_json(
      ChatRequest(model: "claude-sonnet", messages: msgs, stream?: false)
    )
  )
  assert miss_resp.status == 200
  assert Json.decode[ChatResponse](miss_resp.body_text or "") is Ok(first_chat)
  assert not first_chat.usage.cached? and first_chat.usage.cost_usd == 0.00045

  reprov = Web.handle(
    router,
    app_empty,
    HttpServer.post("/admin/keys").with_bearer(admin_tok).with_json(
      ProvisionRequest(key_id: "team-alpha", token: "sk-mo-1", limit_usd: 0.001, rpm_limit: 5)
    )
  )
  assert reprov.status == 200

  stream_hit = Web.handle(
    router,
    app_empty,
    HttpServer.post("/v1/chat/completions").with_bearer("sk-mo-1").with_json(
      ChatRequest(model: "claude-sonnet", messages: msgs, stream?: true)
    )
  )
  assert stream_hit.status == 200
  assert (stream_hit.header("content-type") or "").starts_with?("text/event-stream")
  assert (stream_hit.body_text or "").contains?("event: chunk")
  assert (stream_hit.body_text or "").contains?("data: [DONE]")

  usage_resp = Web.handle(router, app_empty, HttpServer.get("/v1/usage").with_bearer("sk-mo-1"))
  assert Json.decode[GatewayUsage](usage_resp.body_text or "") ==
    Ok(
      GatewayUsage(
        key_id: "team-alpha",
        limit_usd: 0.001,
        spent_usd: 0.00045,
        remaining_usd: 0.00055,
        rpm_limit: 5,
        rpm_used: 2,
        total_cache_hits: 1
      )
    )
end
