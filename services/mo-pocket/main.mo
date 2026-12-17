## `mo-pocket` — Typed single-binary backend-in-a-box (`PocketBase` in Mo): SQLite user
## auth, collection CRUD with ownership rules, OpenAPI 3.1, and `RealtimeHub` SSE events.
module Main
use Crypto
use HttpServer
use Json
use Web

struct ChangeEvent
  seq: Int
  collection: Text
  action: Text
  record_id: Int
  owner: Text
end

struct HubState
  seq: Int
  events: List(ChangeEvent)
end

struct PocketUser
  email: Text
  admin?: Bool
end

struct AuthCredentials
  email: Text
  secret: Text
end

struct SessionToken
  email: Text
  token: Text
end

struct RecordInput
  data: Json
end

struct StoredRecord
  id: Int
  collection: Text
  owner: Text
  data: Json
end

enum PocketError
  Unauthenticated
  ForbiddenAction
  RecordMissing(id: Int)
  EmailConflict(email: Text)
  InvalidCollection(name: Text)
  PocketDbFailed(message: Text)
end

## Validates a safe collection identifier (`snake_case` ASCII).
fn valid_collection?(name: Text) : Bool
  promise
    result implies not name.empty?
  end

  examples
    valid_collection?("tasks")
    valid_collection?("user_notes_2")
    not valid_collection?("../etc")
  end

  return false if name.empty? or name.byte_count > 64
  first = name.chars.first or '0'
  first.ascii_letter? and
    name.chars.all?(fn(c) c.ascii_letter? or c.ascii_digit? or c == '_' end) and
    name == name.ascii_lowercase
end

durable actor RealtimeHub
  state HubState = HubState(seq: 0, events: [])
  calls publish_change, events_since
  every 10.minutes trim_event_log

  promise
    after.seq >= before.seq
  end

  promise on publish_change
    after.seq >= before.seq
  end
end

fn publish_change(
  state: HubState,
  _now: Time,
  collection: Text,
  action: Text,
  record_id: Int,
  owner: Text
) : (HubState, ChangeEvent)
  next_seq = state.seq.saturating_add(1)
  ev = ChangeEvent(
    seq: next_seq,
    collection: collection,
    action: action,
    record_id: record_id,
    owner: owner
  )
  kept = if state.events.size >= 256: state.events.drop(1) else: state.events
  (HubState(seq: next_seq, events: kept.append(ev)), ev)
end

fn events_since(state: HubState, _now: Time, collection: Text, since_seq: Int) : List(ChangeEvent)
  state.events.filter(fn(e) e.collection == collection and e.seq > since_seq end)
end

fn trim_event_log(state: HubState, _now: Time) : HubState
  kept = if state.events.size > 128
    state.events.drop(state.events.size - 128)
  else
    state.events
  end
  HubState(seq: state.seq, events: kept)
end

struct App
  sqlite: Sqlite
  hub: RealtimeHub
  rng: SecureRandom
end

fn open_db(app: App) : Result(Sqlite.Database, PocketError)
  app.sqlite.open("pocket.sqlite").map_error(fn(e) PocketDbFailed(message: "#{e}") end)
end

fn pocket_error_status(err: PocketError) : Int
  case err
    Unauthenticated: 401
    ForbiddenAction: 403
    RecordMissing(id: _): 404
    EmailConflict(email: _): 409
    InvalidCollection(name: _): 400
    PocketDbFailed(message: _): 500
  end
end

fn pocket_error_response(err: PocketError) : HttpServer.Response
  Web.domain_error(pocket_error_status(err), err)
end

fn build_router() : Web.Router(App)
  build_router_with_cors("")
end

fn build_router_with_cors(cors_origin: Text) : Web.Router(App)
  base = Web.new[App]()
  start = if cors_origin.trim.empty?: base else: base.wrap(Web.cors(cors_origin.trim))
  start.post_json[App, AuthCredentials, SessionToken, PocketError](
    "/auth/register",
    "Register a new user account",
    fn(app, _wctx, creds)
      db = try open_db(app)
      post_register(db, app.rng, creds)
    end,
    pocket_error_response
  ).post_json[App, AuthCredentials, SessionToken, PocketError](
    "/auth/login",
    "Authenticate credentials and issue session token",
    fn(app, _wctx, creds)
      db = try open_db(app)
      post_login(db, app.rng, creds)
    end,
    pocket_error_response
  ).post_json[App, RecordInput, StoredRecord, PocketError](
    "/collections/:collection/records",
    "Create a record in a collection",
    fn(app, wctx, body)
      db = try open_db(app)
      user = try verify_session(wctx.request, db)
      collection = case Web.path_param(wctx, "collection")
        Ok(c): c
        Error(_): ""
      end
      post_create_record(user, db, app.hub, collection, body)
    end,
    pocket_error_response
  ).get_json[App, List(StoredRecord), PocketError](
    "/collections/:collection/records",
    "List records in a collection",
    fn(app, wctx)
      db = try open_db(app)
      _user = try verify_session(wctx.request, db)
      collection = case Web.path_param(wctx, "collection")
        Ok(c): c
        Error(_): ""
      end
      get_list_records(db, collection)
    end,
    pocket_error_response
  ).get_json[App, StoredRecord, PocketError](
    "/collections/:collection/records/:id",
    "Fetch a single record by ID",
    fn(app, wctx)
      db = try open_db(app)
      _user = try verify_session(wctx.request, db)
      collection = case Web.path_param(wctx, "collection")
        Ok(c): c
        Error(_): ""
      end
      id = case Web.path_int(wctx, "id")
        Ok(n): n
        Error(_): return Error(RecordMissing(id: 0))
      end
      get_single_record(db, collection, id)
    end,
    pocket_error_response
  ).delete(
    "/collections/:collection/records/:id",
    fn(app, wctx)
      db = case open_db(app)
        Ok(d): d
        Error(e): return pocket_error_response(e)
      end
      user = case verify_session(wctx.request, db)
        Ok(u): u
        Error(e): return pocket_error_response(e)
      end
      collection = case Web.path_param(wctx, "collection")
        Ok(c): c
        Error(e): return Web.param_error_response(e)
      end
      id = case Web.path_int(wctx, "id")
        Ok(n): n
        Error(e): return Web.param_error_response(e)
      end
      case delete_single_record(user, db, app.hub, collection, id)
        Ok(_): HttpServer.no_content()
        Error(e): pocket_error_response(e)
      end
    end
  ).get(
    "/realtime/:collection",
    fn(app, wctx)
      db = case open_db(app)
        Ok(d): d
        Error(e): return pocket_error_response(e)
      end
      _user = case verify_session(wctx.request, db)
        Ok(u): u
        Error(e): return pocket_error_response(e)
      end
      collection = case Web.path_param(wctx, "collection")
        Ok(c): c
        Error(e): return Web.param_error_response(e)
      end
      since = case Web.optional_query_int(wctx, "since")
        Ok(v): v
        Error(e): return Web.param_error_response(e)
      end
      case get_realtime_sse(app.hub, collection, since)
        Ok(resp): resp
        Error(e): pocket_error_response(e)
      end
    end
  ).with_openapi("mo-pocket", "0.1.0")
end

fn main(
  http: HttpServer,
  procs: Processes,
  sqlite: Sqlite,
  rng: SecureRandom,
  env: Env,
  hub: RealtimeHub
)
  host = env.get("MO_BIND") or "127.0.0.1"
  port = (env.get("MO_PORT") or "8105").to_int or 8105
  cors_origin = env.get("MO_CORS_ORIGIN") or ""
  listener = case HttpServer.listen(http, HttpServer.config(host, port))
    Ok(l): l
    Error(e): stop "could not listen: #{e}"
  end
  case Web.serve(
    build_router_with_cors(cors_origin),
    App(sqlite: sqlite, hub: hub, rng: rng),
    listener,
    procs
  )
    Ok(_): Unit
    Error(e): stop "server error: #{e}"
  end
end

fn init_pocket_db(db: Sqlite.Database) : Result(Unit, PocketError)
  s1 = [
    "CREATE TABLE IF NOT EXISTS users (",
    "  email TEXT PRIMARY KEY,",
    "  secret TEXT NOT NULL,",
    "  is_admin INT NOT NULL,",
    "  token TEXT NOT NULL",
    ")"
  ].join("")
  s2 = [
    "CREATE TABLE IF NOT EXISTS records (",
    "  id INTEGER PRIMARY KEY AUTOINCREMENT,",
    "  collection TEXT NOT NULL,",
    "  owner TEXT NOT NULL,",
    "  payload TEXT NOT NULL",
    ")"
  ].join("")
  try db.run(s1, []).map_error(fn(e) PocketDbFailed(message: "#{e}") end)
  db.run(s2, []).map_error(fn(e) PocketDbFailed(message: "#{e}") end)
end

fn cell_str(row: List(Sqlite.Value), idx: Int) : Text
  if row.get(idx) is Some(Sqlite.String(s)): s else: ""
end

fn cell_int(row: List(Sqlite.Value), idx: Int) : Int
  if row.get(idx) is Some(Sqlite.Integer(n)): n else: 0
end

fn hash_session_token(tok: Text) : Text
  Crypto.sha256(tok.bytes).to_hex
end

fn mint_session_token(rng: SecureRandom) : Text
  "pkt_#{rng.bytes(32).to_hex}"
end

fn verify_session(req: HttpServer.Request, db: Sqlite.Database) : Result(PocketUser, PocketError)
  try init_pocket_db(db)
  tok = try req.bearer_token.or_fail(Unauthenticated)
  return Error(Unauthenticated) if tok.trim.empty?
  tok_hash = hash_session_token(tok)
  rows = try db.query(
    "SELECT email, is_admin FROM users WHERE token = ?",
    [Sqlite.String(tok_hash)]
  ).map_error(fn(e) PocketDbFailed(message: "#{e}") end)
  row = try rows.rows.first.or_fail(Unauthenticated)
  Ok(PocketUser(email: cell_str(row, 0), admin?: cell_int(row, 1) == 1))
end

## Registers a new user account (the first user becomes admin) and issues a session token.
fn post_register(db: Sqlite.Database, rng: SecureRandom, creds: AuthCredentials) : Result(
  SessionToken,
  PocketError
)
  try init_pocket_db(db)
  email = creds.email.trim.ascii_lowercase
  return Error(Unauthenticated) if email.empty? or creds.secret.empty?
  existing = try db.query("SELECT email FROM users WHERE email = ?", [Sqlite.String(email)])
    .map_error(fn(e) PocketDbFailed(message: "#{e}") end)
  return Error(EmailConflict(email: email)) if not existing.rows.empty?

  count_rows = try db.query("SELECT COUNT(*) FROM users", []).map_error(
    fn(e) PocketDbFailed(message: "#{e}") end
  )
  first_user = cell_int(count_rows.rows.first or [], 0) == 0
  pw_hash = try Crypto.hash_password(creds.secret, rng.bytes(16)).map_error(
    fn(e) PocketDbFailed(message: "#{e}") end
  )
  tok = mint_session_token(rng)
  tok_hash = hash_session_token(tok)
  try db.run(
    "INSERT INTO users (email, secret, is_admin, token) VALUES (?, ?, ?, ?)",
    [
      Sqlite.String(email),
      Sqlite.String(pw_hash),
      Sqlite.Integer(if first_user: 1 else: 0),
      Sqlite.String(tok_hash)
    ]
  ).map_error(fn(e) PocketDbFailed(message: "#{e}") end)
  Ok(SessionToken(email: email, token: tok))
end

## Authenticates credentials and returns a freshly rotated session token.
fn post_login(db: Sqlite.Database, rng: SecureRandom, creds: AuthCredentials) : Result(
  SessionToken,
  PocketError
)
  try init_pocket_db(db)
  email = creds.email.trim.ascii_lowercase
  rows = try db.query("SELECT secret FROM users WHERE email = ?", [Sqlite.String(email)]).map_error(
    fn(e) PocketDbFailed(message: "#{e}") end
  )
  row = try rows.rows.first.or_fail(Unauthenticated)
  return Error(Unauthenticated) if not Crypto.verify_password(creds.secret, cell_str(row, 0))
  tok = mint_session_token(rng)
  tok_hash = hash_session_token(tok)
  try db.run(
    "UPDATE users SET token = ? WHERE email = ?",
    [Sqlite.String(tok_hash), Sqlite.String(email)]
  ).map_error(fn(e) PocketDbFailed(message: "#{e}") end)
  Ok(SessionToken(email: email, token: tok))
end

## Creates a typed JSON record in a collection and broadcasts an SSE event via RealtimeHub.
fn post_create_record(
  user: PocketUser,
  db: Sqlite.Database,
  hub: RealtimeHub,
  collection: Text,
  body: RecordInput
) : Result(StoredRecord, PocketError)
  return Error(InvalidCollection(name: collection)) if not valid_collection?(collection)
  try init_pocket_db(db)
  inserted = try db.execute(
    "INSERT INTO records (collection, owner, payload) VALUES (?, ?, ?)",
    [Sqlite.String(collection), Sqlite.String(user.email), Sqlite.String(body.data.to_text)]
  ).map_error(fn(e) PocketDbFailed(message: "#{e}") end)
  rec_id = inserted.last_insert_rowid
  _ev = hub.publish_change(collection, "created", rec_id, user.email)
  Ok(StoredRecord(id: rec_id, collection: collection, owner: user.email, data: body.data))
end

## Lists all records in a collection.
fn get_list_records(db: Sqlite.Database, collection: Text) : Result(List(StoredRecord), PocketError)
  return Error(InvalidCollection(name: collection)) if not valid_collection?(collection)
  try init_pocket_db(db)
  rows = try db.query(
    "SELECT id, owner, payload FROM records WHERE collection = ? ORDER BY id ASC",
    [Sqlite.String(collection)]
  ).map_error(fn(e) PocketDbFailed(message: "#{e}") end)
  Ok(
    rows.rows.map(fn(r)
      parsed = case Json.parse(cell_str(r, 2))
        Ok(j): j
        Error(_): Json.Null
      end
      StoredRecord(id: cell_int(r, 0), collection: collection, owner: cell_str(r, 1), data: parsed)
    end)
  )
end

## Fetches a single record by ID.
fn get_single_record(db: Sqlite.Database, collection: Text, id: Int) : Result(
  StoredRecord,
  PocketError
)
  return Error(InvalidCollection(name: collection)) if not valid_collection?(collection)
  try init_pocket_db(db)
  rows = try db.query(
    "SELECT owner, payload FROM records WHERE collection = ? AND id = ?",
    [Sqlite.String(collection), Sqlite.Integer(id)]
  ).map_error(fn(e) PocketDbFailed(message: "#{e}") end)
  row = try rows.rows.first.or_fail(RecordMissing(id: id))
  parsed = case Json.parse(cell_str(row, 1))
    Ok(j): j
    Error(_): Json.Null
  end
  Ok(StoredRecord(id: id, collection: collection, owner: cell_str(row, 0), data: parsed))
end

## Deletes a record (permitted only for the record's owner or an admin).
fn delete_single_record(
  user: PocketUser,
  db: Sqlite.Database,
  hub: RealtimeHub,
  collection: Text,
  id: Int
) : Result(Unit, PocketError)
  rec = try get_single_record(db, collection, id)
  return Error(ForbiddenAction) if not user.admin? and rec.owner != user.email
  try db.run(
    "DELETE FROM records WHERE collection = ? AND id = ?",
    [Sqlite.String(collection), Sqlite.Integer(id)]
  ).map_error(fn(e) PocketDbFailed(message: "#{e}") end)
  _ev = hub.publish_change(collection, "deleted", id, user.email)
  Ok(Unit)
end

## Streams collection change events after `since` as Server-Sent Events (`text/event-stream`).
fn get_realtime_sse(hub: RealtimeHub, collection: Text, since: Option(Int)) : Result(
  HttpServer.Response,
  PocketError
)
  return Error(InvalidCollection(name: collection)) if not valid_collection?(collection)
  events = hub.events_since(collection, since or 0)
  sse_items = events.map(
    fn(ev) HttpServer.SseEvent(event: Some(ev.action), id: Some("#{ev.seq}"), data: Json.encode(ev)) end
  )
  Ok(HttpServer.sse_response(sse_items))
end

test "auth, ownership ACLs, record CRUD, OpenAPI 3.1, and RealtimeHub SSE feed"
  sqlite = Sqlite.in_memory()
  hub = Actor.start(RealtimeHub)
  rng = SecureRandom.seeded(42)
  router = build_router()
  app = App(sqlite: sqlite, hub: hub, rng: rng)

  r_admin = Web.handle(
    router,
    app,
    HttpServer.post("/auth/register").with_json(
      AuthCredentials(email: "ada@mo.dev", secret: "pw-admin")
    )
  )
  assert r_admin.status == 200
  assert Json.decode[SessionToken](r_admin.body_text or "") is Ok(admin_reg_tok)
  assert admin_reg_tok.token.starts_with?("pkt_") and admin_reg_tok.token.byte_count == 68

  bad_login = Web.handle(
    router,
    app,
    HttpServer.post("/auth/login").with_json(
      AuthCredentials(email: "ada@mo.dev", secret: "wrong-pw")
    )
  )
  assert bad_login.status == 401

  ok_login = Web.handle(
    router,
    app,
    HttpServer.post("/auth/login").with_json(
      AuthCredentials(email: "ada@mo.dev", secret: "pw-admin")
    )
  )
  assert ok_login.status == 200
  assert Json.decode[SessionToken](ok_login.body_text or "") is Ok(admin_tok)
  assert admin_tok.token != admin_reg_tok.token

  r_member = Web.handle(
    router,
    app,
    HttpServer.post("/auth/register").with_json(
      AuthCredentials(email: "bob@mo.dev", secret: "pw-bob")
    )
  )
  assert Json.decode[SessionToken](r_member.body_text or "") is Ok(bob_tok)

  dup = Web.handle(
    router,
    app,
    HttpServer.post("/auth/register").with_json(
      AuthCredentials(email: "bob@mo.dev", secret: "pw-bob")
    )
  )
  assert dup.status == 409

  unauth = Web.handle(
    router,
    app,
    HttpServer.post("/collections/tasks/records").with_json(
      RecordInput(data: Json.Object({"title": Json.String("Ship Mo")}))
    )
  )
  assert unauth.status == 401

  forged = Web.handle(
    router,
    app,
    HttpServer.get("/collections/tasks/records").with_bearer("pkt_ada@mo.dev_8")
  )
  assert forged.status == 401

  created = Web.handle(
    router,
    app,
    HttpServer.post("/collections/tasks/records").with_bearer(admin_tok.token).with_json(
      RecordInput(data: Json.Object({"title": Json.String("Ship Mo")}))
    )
  )
  assert created.status == 200
  assert Json.decode[StoredRecord](created.body_text or "") is Ok(rec1)
  assert rec1.id == 1 and rec1.owner == "ada@mo.dev"

  unauth_list = Web.handle(router, app, HttpServer.get("/collections/tasks/records"))
  assert unauth_list.status == 401

  auth_list = Web.handle(
    router,
    app,
    HttpServer.get("/collections/tasks/records").with_bearer(bob_tok.token)
  )
  assert auth_list.status == 200

  forbidden_del = Web.handle(
    router,
    app,
    HttpServer.delete("/collections/tasks/records/1").with_bearer(bob_tok.token)
  )
  assert forbidden_del.status == 403

  ok_del = Web.handle(
    router,
    app,
    HttpServer.delete("/collections/tasks/records/1").with_bearer(admin_tok.token)
  )
  assert ok_del.status == 204

  unauth_sse = Web.handle(router, app, HttpServer.get("/realtime/tasks").with_query("since", "0"))
  assert unauth_sse.status == 401

  sse = Web.handle(
    router,
    app,
    HttpServer.get("/realtime/tasks").with_bearer(admin_tok.token).with_query("since", "0")
  )
  assert sse.status == 200
  assert (sse.body_text or "").contains?("event: created")
  assert (sse.body_text or "").contains?("event: deleted")

  openapi = Web.handle(router, app, HttpServer.get("/openapi.json"))
  assert openapi.status == 200
  assert (openapi.body_text or "").contains?("\"/collections/{collection}/records\"")
end
