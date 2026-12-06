module Main
use HttpServer
use Json
use Web

struct Principal
  login: Text
end

struct CreateTask
  title: Text
end

struct TaskRow
  id: Int
  title: Text
  owner: Text
end

enum ApiError
  Unauthorized
  TaskMissing(id: Int)
  DbFailed(message: Text)
end

struct App
  db: Sqlite.Database
  env: Env
end

fn api_error_response(err: ApiError) : HttpServer.Response
  case err
    Unauthorized: Web.domain_error(401, err)
    TaskMissing(id: _): Web.domain_error(404, err)
    DbFailed(message: _): Web.domain_error(500, err)
  end
end

fn map_sql(res: Result(T, SqliteError)) : Result(T, ApiError)
  res.map_error(fn(e) DbFailed(message: "#{e}") end)
end

fn init_schema(db: Sqlite.Database) : Result(Unit, ApiError)
  map_sql(
    db.run(
      "CREATE TABLE IF NOT EXISTS tasks(id INTEGER PRIMARY KEY AUTOINCREMENT, title TEXT NOT NULL, owner TEXT NOT NULL)",
      []
    )
  )
end

fn authenticate(req: HttpServer.Request, env: Env) : Result(Principal, ApiError)
  secret = env.get("API_SECRET") or "dev-secret"
  token = req.bearer_token or ""
  return Error(Unauthorized) if token != secret
  Ok(Principal(login: "grace"))
end

## Inserts a task into SQLite and returns the created record.
fn create_task(user: Principal, db: Sqlite.Database, body: CreateTask) : Result(TaskRow, ApiError)
  try init_schema(db)
  try map_sql(
    db.run(
      "INSERT INTO tasks(title, owner) VALUES (?, ?)",
      [Sqlite.String(body.title), Sqlite.String(user.login)]
    )
  )
  rows = try map_sql(db.query("SELECT last_insert_rowid()", []))
  case rows.rows
    [[Sqlite.Integer(id)]]: Ok(TaskRow(id: id, title: body.title, owner: user.login))
    _: Error(DbFailed(message: "missing rowid"))
  end
end

## Looks up a single task by id.
fn get_task(db: Sqlite.Database, id: Int) : Result(TaskRow, ApiError)
  try init_schema(db)
  rows = try map_sql(
    db.query("SELECT id, title, owner FROM tasks WHERE id = ?", [Sqlite.Integer(id)])
  )
  case rows.rows
    [[Sqlite.Integer(rid), Sqlite.String(title), Sqlite.String(owner)]]: Ok(
      TaskRow(id: rid, title: title, owner: owner)
    )
    []: Error(TaskMissing(id: id))
    _: Error(DbFailed(message: "unexpected row shape"))
  end
end

## Lists tasks with an optional limit query parameter.
fn list_tasks(db: Sqlite.Database, limit: Option(Int)) : Result(List(TaskRow), ApiError)
  try init_schema(db)
  cap = limit or 50
  rows = try map_sql(
    db.query("SELECT id, title, owner FROM tasks ORDER BY id ASC LIMIT ?", [Sqlite.Integer(cap)])
  )
  var out = []
  for row in rows.rows
    case row
      [Sqlite.Integer(rid), Sqlite.String(title), Sqlite.String(owner)]: out = out.append(
        TaskRow(id: rid, title: title, owner: owner)
      )
      _: return Error(DbFailed(message: "unexpected row"))
    end
  end
  Ok(out)
end

fn build_router() : Web.Router(App)
  Web.new[App]().wrap(Web.cors[App]("*")).post_json[App, CreateTask, TaskRow, ApiError](
    "/tasks",
    "create_task",
    fn(app, wctx, body)
      user = try authenticate(wctx.request, app.env)
      create_task(user, app.db, body)
    end,
    api_error_response
  ).get_json[App, TaskRow, ApiError](
    "/tasks/:id",
    "get_task",
    fn(app, wctx)
      case wctx.path_int("id")
        Ok(id): get_task(app.db, id)
        Error(_): Error(TaskMissing(id: -1))
      end
    end,
    api_error_response
  ).get_json[App, List(TaskRow), ApiError](
    "/tasks",
    "list_tasks",
    fn(app, wctx)
      case wctx.request.query_param("limit")
        None: list_tasks(app.db, None)
        Some(_):
          case wctx.query_int("limit")
            Ok(limit): list_tasks(app.db, Some(limit))
            Error(_): Error(DbFailed(message: "invalid limit"))
          end
      end
    end,
    api_error_response
  ).with_openapi("Tasks API", "1.0.0")
end

test "sqlite-backed web server end to end via Web.handle"
  sqlite = Sqlite.in_memory()
  db = sqlite.open("tasks.db") or stop "open failed"
  env = Env.of({"API_SECRET": "k1"})
  app = App(db: db, env: env)
  router = build_router()

  created = Web.handle(
    router,
    app,
    HttpServer.post("/tasks").with_bearer("k1").with_json(CreateTask(title: "write docs"))
  )
  assert created.status == 200
  assert Json.decode_strict[TaskRow](created.body_text or "") ==
    Ok(TaskRow(id: 1, title: "write docs", owner: "grace"))

  fetched = Web.handle(router, app, HttpServer.get("/tasks/1"))
  assert fetched.status == 200
  assert Json.decode_strict[TaskRow](fetched.body_text or "") ==
    Ok(TaskRow(id: 1, title: "write docs", owner: "grace"))

  missing = Web.handle(router, app, HttpServer.get("/tasks/99"))
  assert missing.status == 404

  listed = Web.handle(router, app, HttpServer.get("/tasks?limit=5"))
  assert listed.status == 200
  assert Json.decode_strict[List(TaskRow)](listed.body_text or "") ==
    Ok([TaskRow(id: 1, title: "write docs", owner: "grace")])

  docs = Web.handle(router, app, HttpServer.get("/docs"))
  assert docs.status == 200
  assert (docs.body_text or "").contains?("/openapi.json")
end
