## Arvo + Inertia v2 full-stack starter server demonstrating pure-Mo `Web.Router`,
## `scope`, confined `static_dir` asset mounts, optional/required `Member` auth, encrypted SQLite
## sessions, double-submit CSRF, flash error bags, multipart CSV uploads, and audit trails.
module Main
use Arvo.Inertia
use Arvo.WebTest
use HttpServer
use Json
use Routes
use Web

struct App
  sql: Sqlite
  clock: Clock
  files: ReadFiles
  env: Env
  rng: SecureRandom
end

fn app_error_response(err: Routes.AppError) : HttpServer.Response
  status = case err
    Routes.Unauthenticated: 401
    Routes.Forbidden: 403
    Routes.BillNotFound(id: _): 404
    Routes.VersionConflict(id: _): 409
    Routes.BadUpload(reason: _): 422
    Routes.ServerFailed(reason: _): 500
  end
  HttpServer.json_status(status, err)
end

fn open_db(app: App) : Result(Sqlite.Database, Routes.AppError)
  app.sql.open("starter.sqlite").map_error(fn(e) Routes.ServerFailed(reason: "#{e}") end)
end

fn try_viewer(app: App, db: Sqlite.Database, req: HttpServer.Request) : Option(Routes.Member)
  case Routes.authenticate(req, db, app.rng, app.clock, app.env)
    Ok(m): Some(m)
    Error(_): None
  end
end

fn finish_response(res: Result(HttpServer.Response, Routes.AppError)) : HttpServer.Response
  case res
    Ok(r): r
    Error(err): app_error_response(err)
  end
end

fn handle_show_login(app: App, wctx: Web.Context) : HttpServer.Response
  finish_response(
    case open_db(app)
      Error(e): Error(e)
      Ok(db): Routes.show_login(wctx.request, try_viewer(app, db, wctx.request), app.files, app.env)
    end
  )
end

fn handle_post_login(app: App, wctx: Web.Context) : HttpServer.Response
  finish_response(
    case open_db(app)
      Error(e): Error(e)
      Ok(db): Routes.post_login(wctx.request, db, app.rng, app.clock, app.env)
    end
  )
end

fn handle_post_logout(app: App, wctx: Web.Context) : HttpServer.Response
  finish_response(
    case open_db(app)
      Error(e): Error(e)
      Ok(db):
        case Routes.authenticate(wctx.request, db, app.rng, app.clock, app.env)
          Error(e): Error(e)
          Ok(member): Routes.post_logout(wctx.request, member, db, app.env)
        end
    end
  )
end

fn handle_home(app: App, wctx: Web.Context) : HttpServer.Response
  finish_response(
    case open_db(app)
      Error(e): Error(e)
      Ok(db): Routes.home(
        wctx.request,
        try_viewer(app, db, wctx.request),
        db,
        app.files,
        app.env,
        wctx.request.query_param("status")
      )
    end
  )
end

fn handle_create_bill(app: App, wctx: Web.Context) : HttpServer.Response
  finish_response(
    case open_db(app)
      Error(e): Error(e)
      Ok(db):
        case Routes.authenticate(wctx.request, db, app.rng, app.clock, app.env)
          Error(e): Error(e)
          Ok(member): Routes.create_bill(wctx.request, member, db, app.rng, app.clock, app.env)
        end
    end
  )
end

fn handle_pay_bill(app: App, wctx: Web.Context) : HttpServer.Response
  id = case Web.path_int(wctx, "id")
    Ok(v): v
    Error(_): return HttpServer.encoded_json_response(
      400,
      Json.Object({"error": Json.String("invalid id")})
    )
  end
  input = case Json.decode_strict[Routes.PayInput](wctx.request.body)
    Ok(v): v
    Error(_): return HttpServer.encoded_json_response(
      400,
      Json.Object({"error": Json.String("invalid json body")})
    )
  end
  db = case open_db(app)
    Ok(d): d
    Error(e): return app_error_response(e)
  end
  member = case Routes.authenticate(wctx.request, db, app.rng, app.clock, app.env)
    Ok(m): m
    Error(e): return app_error_response(e)
  end
  case Routes.pay_bill(wctx.request, member, db, app.rng, app.clock, id, input)
    Ok(bill): HttpServer.json_status(200, bill)
    Error(e): app_error_response(e)
  end
end

fn handle_import_csv(app: App, wctx: Web.Context) : HttpServer.Response
  db = case open_db(app)
    Ok(d): d
    Error(e): return app_error_response(e)
  end
  member = case Routes.authenticate(wctx.request, db, app.rng, app.clock, app.env)
    Ok(m): m
    Error(e): return app_error_response(e)
  end
  case Routes.import_csv(wctx.request, member, db, app.rng, app.clock)
    Ok(counts): HttpServer.json_status(200, counts)
    Error(e): app_error_response(e)
  end
end

fn build_router() : Web.Router(App)
  bills = Web.new[App]().post("", handle_create_bill).post("/:id/pay", handle_pay_bill)
  imports = Web.new[App]().post("/csv", handle_import_csv)
  Web.new[App]().static_dir("/assets", "public/assets", fn(app) app.files end).get(
    "/login",
    handle_show_login
  ).post("/login", handle_post_login).post("/logout", handle_post_logout).get("/", handle_home)
    .scope("/bills", bills).scope("/imports", imports)
end

fn main(
  http: HttpServer,
  procs: Processes,
  sql: Sqlite,
  clock: Clock,
  files: ReadFiles,
  env: Env,
  rng: SecureRandom
)
  host = env.get("MO_BIND") or "127.0.0.1"
  port = (env.get("MO_PORT") or "8080").to_int or 8080
  app = App(sql: sql, clock: clock, files: files, env: env, rng: rng)
  listener = case HttpServer.listen(http, HttpServer.config(host, port))
    Ok(l): l
    Error(e): stop "could not listen: #{e}"
  end
  case Web.serve(build_router(), app, listener, procs)
    Ok(_): Unit
    Error(e): stop "server error: #{e}"
  end
end

fn must_page(res: HttpServer.Response) : WebTest.InertiaPage
  case WebTest.inertia_page(res)
    Ok(p): p
    Error(_): stop "expected valid Inertia page"
  end
end

test "end-to-end Arvo + Inertia v2 flow: manifest, static ETag/304, auth, CSRF, flash, partial reload, multipart CSV + audit, optimistic lock, and logout"
  manifest_json = """
    {
      "src/main.tsx": {
        "file": "assets/main-a1b2c3d4.js",
        "css": ["assets/main-f9e8d7c6.css"],
        "isEntry": true
      }
    }
    """
  files = Files.in_memory({
    "public/manifest.json": manifest_json,
    "public/assets/main-a1b2c3d4.js": "console.log('arvo starter');",
    "public/assets/main-f9e8d7c6.css": "body{margin:0}"
  }).read_only
  expected_version = Inertia.version_from_manifest(manifest_json.bytes)

  sql = Sqlite.in_memory()
  rng = SecureRandom.seeded(2026)
  t0 = Time.parse("2026-11-22T09:00:00Z") or stop "t0"
  clock = Clock.fixed(t0)
  env = Env.of({
    "ARVO_SECRET_KEY": "1111111111111111111111111111111122222222222222222222222222222222",
    "ARVO_ALLOWLIST": "ada@household.local,grace@household.local",
    "ARVO_SEED_PASSWORD": "horse-staple-battery",
    "ARVO_INSECURE_COOKIES": "1"
  })
  app = App(sql: sql, clock: clock, files: files, env: env, rng: rng)
  router = build_router()

  asset_res = Web.handle(router, app, HttpServer.get("/assets/main-a1b2c3d4.js"))
  assert asset_res.status == 200
  assert asset_res.header("Content-Type") == Some("text/javascript; charset=utf-8")
  assert asset_res.header("Cache-Control") == Some("public, max-age=31536000, immutable")
  etag = asset_res.header("ETag") or ""
  assert not etag.empty?

  not_mod = Web.handle(
    router,
    app,
    HttpServer.get("/assets/main-a1b2c3d4.js").with_header("If-None-Match", etag)
  )
  assert not_mod.status == 304 and not_mod.body.size == 0

  guest = WebTest.new().with_header("Host", "localhost:8080")
  home_guest = Web.handle(router, app, WebTest.prepare(guest, HttpServer.get("/")))
  assert home_guest.status == 303
  assert WebTest.redirect_location(home_guest) == Some("/login")

  unauth_post = Web.handle(
    router,
    app,
    WebTest.prepare(
      guest,
      HttpServer.post("/bills/1/pay").with_json(Routes.PayInput(expected_version: 1, reason: None))
    )
  )
  assert unauth_post.status == 401

  login_html_res = Web.handle(router, app, WebTest.prepare(guest, HttpServer.get("/login")))
  assert login_html_res.status == 200
  login_html = login_html_res.body_text or ""
  assert login_html.contains?("/assets/main-a1b2c3d4.js")
  assert login_html.contains?("/assets/main-f9e8d7c6.css")
  login_page = must_page(login_html_res)
  assert login_page.component == "Login"
  assert login_page.version == expected_version
  assert (login_page.props.get("auth") or Json.String("bad")) == Json.Null

  login_form = HttpServer.post("/login").with_bytes(
    "email=Ada%40Household.Local&password=horse-staple-battery".bytes,
    "application/x-www-form-urlencoded"
  )
  login_res = Web.handle(router, app, WebTest.prepare(guest, login_form))
  assert login_res.status == 303
  assert WebTest.redirect_location(login_res) == Some("/")
  set_cookies = login_res.headers_named("Set-Cookie")
  assert set_cookies.any?(fn(c) c.starts_with?("arvo_session=") and c.contains?("HttpOnly") end)
  assert set_cookies.any?(fn(c) c.starts_with?("XSRF-TOKEN=") and not c.contains?("HttpOnly") end)

  authed = WebTest.absorb(guest, login_res)
  assert WebTest.cookie(authed, "arvo_session") != None
  assert WebTest.cookie(authed, "XSRF-TOKEN") != None

  home_html_res = Web.handle(router, app, WebTest.prepare(authed, HttpServer.get("/")))
  assert home_html_res.status == 200
  home_html = home_html_res.body_text or ""
  assert home_html.contains?("&lt;Utility&gt;")
  assert not home_html.contains?("<Utility>")
  home_initial = must_page(home_html_res)
  assert home_initial.component == "Home"
  assert Json.Object(home_initial.props).text_at("auth.display_name") ==
    Some("Ada & Household <Team>")
  assert Json.Object(home_initial.props).text_at("flash.notice") == Some("Signed in")
  authed_clean = WebTest.absorb(authed, home_html_res)
  assert WebTest.cookie(authed_clean, "arvo_flash") == None

  revisit_login = Web.handle(router, app, WebTest.prepare(authed_clean, HttpServer.get("/login")))
  assert revisit_login.status == 303 and WebTest.redirect_location(revisit_login) == Some("/")

  csrf_missing_res = Web.handle(
    router,
    app,
    WebTest.prepare_without_csrf(
      authed_clean,
      HttpServer.post("/bills").with_bytes(
        "name=Water&category=utilities&amount_cents=4200".bytes,
        "application/x-www-form-urlencoded"
      )
    )
  )
  assert csrf_missing_res.status == 403

  bad_bill_req = WebTest.prepare(
    authed_clean,
    HttpServer.post("/bills").with_header("Referer", "http://localhost:8080/?status=due").with_bytes(
      "name=&category=invalid_cat&amount_cents=0".bytes,
      "application/x-www-form-urlencoded"
    )
  )
  bad_bill_res = Web.handle(router, app, bad_bill_req)
  assert bad_bill_res.status == 303
  assert WebTest.redirect_location(bad_bill_res) == Some("/?status=due")
  with_err_flash = WebTest.absorb(authed_clean, bad_bill_res)
  assert WebTest.cookie(with_err_flash, "arvo_flash") != None

  xhr_client = WebTest.with_inertia(with_err_flash, expected_version)
  err_page_res = Web.handle(
    router,
    app,
    WebTest.prepare(xhr_client, HttpServer.get("/?status=due"))
  )
  assert err_page_res.status == 200
  assert err_page_res.header("X-Inertia") == Some("true")
  err_page = must_page(err_page_res)
  assert err_page.url == "/?status=due"
  err_doc = Json.Object(err_page.props)
  assert err_doc.text_at("errors.name") == Some("can't be blank")
  assert err_doc.text_at("errors.category") != None
  assert err_doc.text_at("errors.amount_cents") == Some("must be greater than 0")

  after_flash_cleared = WebTest.absorb(xhr_client, err_page_res)
  assert WebTest.cookie(after_flash_cleared, "arvo_flash") == None
  second_read_res = Web.handle(
    router,
    app,
    WebTest.prepare(after_flash_cleared, HttpServer.get("/"))
  )
  second_page = must_page(second_read_res)
  assert second_page.props.get("errors") == Some(Json.Object({}))

  good_bill_res = Web.handle(
    router,
    app,
    WebTest.prepare(
      after_flash_cleared,
      HttpServer.post("/bills").with_bytes(
        "name=Fiber+Internet&category=utilities&amount_cents=7500".bytes,
        "application/x-www-form-urlencoded"
      )
    )
  )
  assert good_bill_res.status == 303 and WebTest.redirect_location(good_bill_res) == Some("/")
  c_after_create = WebTest.absorb(after_flash_cleared, good_bill_res)

  partial_req = WebTest.prepare(
    c_after_create,
    HttpServer.get("/").with_header("X-Inertia-Partial-Component", "Home").with_header(
      "X-Inertia-Partial-Data",
      "total_due_cents"
    )
  )
  partial_res = Web.handle(router, app, partial_req)
  assert partial_res.status == 200
  partial_page = must_page(partial_res)
  assert Json.Object(partial_page.props).int_at("total_due_cents") == Some(22000)
  assert partial_page.props.get("errors") == Some(Json.Object({}))
  assert partial_page.props.get("audit_feed") == None
  assert partial_page.props.get("auth") == None
  c_ready = WebTest.absorb(c_after_create, partial_res)

  stale_client = WebTest.with_inertia(c_ready, "outdated-manifest-sha")
  mismatch_res = Web.handle(
    router,
    app,
    WebTest.prepare(stale_client, HttpServer.get("/?status=due"))
  )
  assert mismatch_res.status == 409
  assert mismatch_res.header("X-Inertia-Location") == Some("/?status=due")

  csv_payload = "name,category,amount_cents\n\"City Water, East\",utilities,3800\nRent,housing,185000\n"
  mp_body = Bytes.join([
    "--arvoBoundary\r\nContent-Disposition: form-data; name=\"default_category\"\r\n\r\nutilities\r\n"
      .bytes,
    "--arvoBoundary\r\nContent-Disposition: form-data; name=\"statement\"; filename=\"bills.csv\"\r\nContent-Type: text/csv\r\n\r\n"
      .bytes,
    csv_payload.bytes,
    "\r\n--arvoBoundary--\r\n".bytes
  ])
  upload_res = Web.handle(
    router,
    app,
    WebTest.prepare(
      c_ready,
      HttpServer.post("/imports/csv").with_bytes(
        mp_body,
        "multipart/form-data; boundary=arvoBoundary"
      )
    )
  )
  assert upload_res.status == 200
  assert Json.decode_strict[Map(Text, Int)](upload_res.body_text or "") == Ok({"imported": 2})

  db = case sql.open("starter.sqlite")
    Ok(opened): opened
    Error(_): stop "expected starter database"
  end
  assert db.query("SELECT name FROM bills WHERE amount_cents = 3800", []) is Ok(water) and
    water.rows == [[Sqlite.String("City Water, East")]]

  invalid_csv = "name,category,amount_cents\nRollback bill,utilities,9100\nInvalid bill,housing,0\n"
  invalid_body = (mp_body.decode_utf8 or stop "multipart body is UTF-8").replace(
    csv_payload,
    invalid_csv
  ).bytes
  invalid_upload = Web.handle(
    router,
    app,
    WebTest.prepare(
      c_ready,
      HttpServer.post("/imports/csv").with_bytes(
        invalid_body,
        "multipart/form-data; boundary=arvoBoundary"
      )
    )
  )
  assert invalid_upload.status == 422
  assert db.query("SELECT name FROM bills WHERE name = ?", [Sqlite.String("Rollback bill")]) is
    Ok(rolled_back) and
    rolled_back.rows.empty?

  pay_ok_res = Web.handle(
    router,
    app,
    WebTest.prepare(
      c_ready,
      HttpServer.post("/bills/1/pay").with_json(
        Routes.PayInput(expected_version: 1, reason: Some("Paid from checking"))
      )
    )
  )
  assert pay_ok_res.status == 200
  paid_bill = case Json.decode_strict[Routes.Bill](pay_ok_res.body_text or "")
    Ok(b): b
    Error(_): stop "expected decoded Bill"
  end
  assert paid_bill.status == "in_flight" and paid_bill.version == 2

  stale_pay_res = Web.handle(
    router,
    app,
    WebTest.prepare(
      c_ready,
      HttpServer.post("/bills/1/pay").with_json(Routes.PayInput(expected_version: 1, reason: None))
    )
  )
  assert stale_pay_res.status == 409

  feed_res = Web.handle(router, app, WebTest.prepare(c_ready, HttpServer.get("/")))
  feed_page = must_page(feed_res)
  feed_items = Json.Object(feed_page.props).list_at("audit_feed") or []
  assert feed_items.size == 4

  logout_res = Web.handle(router, app, WebTest.prepare(c_ready, HttpServer.post("/logout")))
  assert logout_res.status == 303
  assert WebTest.redirect_location(logout_res) == Some("/login")

  replayed_res = Web.handle(router, app, WebTest.prepare(c_ready, HttpServer.get("/")))
  assert replayed_res.status == 303 and WebTest.redirect_location(replayed_res) == Some("/login")

  replayed_api = Web.handle(
    router,
    app,
    WebTest.prepare(
      c_ready,
      HttpServer.post("/bills/1/pay").with_json(Routes.PayInput(expected_version: 2, reason: None))
    )
  )
  assert replayed_api.status == 401

  logged_out = WebTest.absorb(c_ready, logout_res)
  assert WebTest.cookie(logged_out, "arvo_session") == None
  assert WebTest.cookie(logged_out, "XSRF-TOKEN") == None
end
