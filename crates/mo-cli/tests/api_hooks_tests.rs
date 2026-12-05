#![forbid(unsafe_code)]
#![cfg(unix)]

mod support;

use std::error::Error;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn scratch(tag: &str) -> Result<PathBuf, Box<dyn Error>> {
    let dir = std::env::temp_dir().join(format!("mo-start-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("data"))?;
    Ok(dir)
}

fn program(table: &str, fails: bool) -> String {
    let refuse = if fails {
        "  return Error(\"told to fail\") if env.get(\"FAIL_START\") == None\n"
    } else {
        ""
    };
    format!(
        "module Main\nuse Api\nuse Json\n\napi\n  sqlite db from \"app.db\"\n  job \"migrate\" migrate every start\n  get \"/rows\" rows\nend\n\n\
         fn migrate(_payload: Json, db: Sqlite.Database, env: Env) : Result(Unit, Text)\n\
         {refuse}  return Error(\"told to fail\") if env.get(\"FAIL_START\") == Some(\"1\")\n\
         \x20 _ = try db.run(\"CREATE TABLE IF NOT EXISTS {table} (body TEXT)\", []).map_error(fn(e) \"#{{e}}\" end)\n\
         \x20 _ = try db.run(\"INSERT INTO {table} (body) VALUES ('started')\", []).map_error(fn(e) \"#{{e}}\" end)\n\
         \x20 Ok(Unit)\nend\n\n\
         fn rows(db: Sqlite.Database) : Api.Response\n\
         \x20 case db.query(\"SELECT body FROM {table}\", [])\n\
         \x20   Ok(found): Api.text_response(200, \"{table} #{{found.rows.size}}\")\n\
         \x20   Error(e): Api.text_response(500, \"#{{e}}\")\n\
         \x20 end\nend\n\n\
         test \"a start job runs before the first request, and a failed one answers for every request\"\n\
         \x20 assert ApiTest.send(Main, Api.get(\"/rows\")).text == \"{table} 1\"\n\
         \x20 app = ApiTest.start(Main)\n\
         \x20 assert app.send(Api.get(\"/rows\")).text == \"{table} 1\"\n\
         \x20 assert app.send(Api.get(\"/rows\")).text == \"{table} 1\"\n\
         \x20 failing = Env.of({{\"FAIL_START\": \"1\"}})\n\
         \x20 refused = ApiTest.send(Main, Api.get(\"/rows\"), failing)\n\
         \x20 assert refused.status == 500\n\
         \x20 assert refused.text == \"job migrate failed at start: told to fail\"\n\
         \x20 assert ApiTest.start(Main, failing).send(Api.get(\"/rows\")).status == 500\n\
         end\n"
    )
}

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = support::stop_server(&mut self.0);
    }
}

fn serve(dir: &Path) -> Result<(Server, u16), Box<dyn Error>> {
    let ready = dir.join("ready.json");
    let _ = fs::remove_file(&ready);
    let child = Command::new(env!("CARGO_BIN_EXE_mo"))
        .args(["serve", "main.mo", "--data", "data", "--port", "0"])
        .args(["--ready-file", "ready.json", "--admin-socket", "admin.sock"])
        .current_dir(dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let server = Server(child);
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if let Ok(raw) = fs::read_to_string(&ready)
            && let Some(at) = raw.find("\"port\":")
        {
            let digits: String = raw[at + 7..]
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            return Ok((server, digits.parse()?));
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    Err("mo serve did not become ready".into())
}

fn exchange(port: u16, path: &str, headers: &str) -> Result<(String, String), Box<dyn Error>> {
    let mut stream = TcpStream::connect(("127.0.0.1", port))?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: localhost\r\n{headers}Connection: close\r\n\r\n"
    )?;
    let mut reply = String::new();
    stream.read_to_string(&mut reply)?;
    let (head, body) = reply.split_once("\r\n\r\n").ok_or("no body")?;
    Ok((head.to_string(), body.to_string()))
}

fn get(port: u16, path: &str) -> Result<String, Box<dyn Error>> {
    let (head, body) = exchange(port, path, "")?;
    let status = head.split(' ').nth(1).ok_or("no status")?;
    Ok(format!("{status} {body}"))
}

#[test]
fn a_start_job_runs_before_the_first_request_and_a_failed_one_stops_the_server()
-> Result<(), Box<dyn Error>> {
    let dir = scratch("boot")?;
    fs::write(dir.join("main.mo"), program("notes", false))?;
    let tested = Command::new(env!("CARGO_BIN_EXE_mo"))
        .args(["test", "main.mo"])
        .current_dir(&dir)
        .output()?;
    assert!(
        tested.status.success(),
        "{}{}",
        String::from_utf8_lossy(&tested.stdout),
        String::from_utf8_lossy(&tested.stderr)
    );

    let (server, port) = serve(&dir)?;
    assert_eq!(get(port, "/rows")?, "200 notes 1");
    drop(server);

    let refused = Command::new(env!("CARGO_BIN_EXE_mo"))
        .args(["serve", "main.mo", "--data", "data", "--port", "0"])
        .env("FAIL_START", "1")
        .current_dir(&dir)
        .output()?;
    assert_eq!(refused.status.code(), Some(1));
    assert!(refused.stdout.is_empty(), "it never listened");
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.contains("mo serve did not start: job migrate failed at start: told to fail"),
        "{stderr}"
    );
    Ok(())
}

#[test]
fn a_reload_runs_the_new_start_job_first_and_keeps_the_old_code_when_it_fails()
-> Result<(), Box<dyn Error>> {
    let dir = scratch("reload")?;
    fs::write(dir.join("main.mo"), program("first", false))?;
    for (folder, table, fails) in [("bad", "never", true), ("good", "second", false)] {
        fs::create_dir_all(dir.join(folder))?;
        fs::write(dir.join(folder).join("main.mo"), program(table, fails))?;
    }
    let (_server, port) = serve(&dir)?;
    assert_eq!(get(port, "/rows")?, "200 first 1");

    let push = |file: &str| {
        Command::new(env!("CARGO_BIN_EXE_mo"))
            .args(["push", file, "--admin-socket", "admin.sock"])
            .current_dir(&dir)
            .output()
    };
    let refused = push("bad/main.mo")?;
    assert_eq!(refused.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.contains("job migrate failed at start: told to fail"),
        "{stderr}"
    );
    assert_eq!(get(port, "/rows")?, "200 first 1");

    let accepted = push("good/main.mo")?;
    assert!(
        accepted.status.success(),
        "{}",
        String::from_utf8_lossy(&accepted.stderr)
    );
    assert_eq!(get(port, "/rows")?, "200 second 1");
    Ok(())
}

const WRAPPED: &str = r##"module Main
use Api

api
  sqlite db from "app.db"
  wrap stamp
  wrap count_hits
  get "/open" open_page
  get "/hits" hits
  scope "/admin"
    wrap admins_only
    get "/users/:id" user
  end
end

fn stamp(req: Api.Request, next: fn(Api.Request) : Api.Response) : Api.Response
  next(req.with_header("X-Seen-By", "stamp")).with_header("X-Stamp", "outer")
end

fn count_hits(req: Api.Request, next: fn(Api.Request) : Api.Response, db: Sqlite.Database) : Api
  .Response
  case record_hit(db, req.path)
    Ok(_): next(req)
    Error(e): Api.text_response(500, e)
  end
end

fn record_hit(db: Sqlite.Database, path: Text) : Result(Unit, Text)
  _ = try db.run("CREATE TABLE IF NOT EXISTS hits (path TEXT)", []).map_error(fn(e) "#{e}" end)
  _ = try db.run("INSERT INTO hits (path) VALUES (?)", [Sqlite.String(path)]).map_error(
    fn(e) "#{e}" end
  )
  Ok(Unit)
end

fn admins_only(req: Api.Request, next: fn(Api.Request) : Api.Response, env: Env) : Api.Response
  return Api.text_response(403, "admins only") if req.bearer_token !=
    Some(env.get("ADMIN") or "secret")
  next(req)
end

fn open_page(req: Api.Request) : Api.Response
  Api.text_response(200, req.header("X-Seen-By") or "unseen")
end

fn hits(db: Sqlite.Database) : Api.Response
  case db.query("SELECT path FROM hits", [])
    Ok(found): Api.text_response(200, "#{found.rows.size}")
    Error(e): Api.text_response(500, "#{e}")
  end
end

fn user(id: Int) : Api.Response
  Api.text_response(200, "user #{id}")
end

test "wrappers run outermost first, see every route in their block, and can answer without the route"
  app = ApiTest.start(Main)
  open = app.send(Api.get("/open"))
  assert open.text == "stamp"
  assert open.header("X-Stamp") == Some("outer")

  refused = app.send(Api.get("/admin/users/7"))
  assert refused.status == 403
  assert refused.header("X-Stamp") == Some("outer")
  assert app.send(Api.get("/admin/users/7").with_bearer("secret")).text == "user 7"

  invalid = app.send(Api.get("/admin/users/seven").with_bearer("secret"))
  assert invalid.status == 422
  assert invalid.header("X-Stamp") == Some("outer")

  assert app.send(Api.get("/hits")).text == "5"
  assert app.send(Api.get("/missing")).header("X-Stamp") == None
end
"##;

#[test]
fn wrappers_run_around_every_route_of_their_block_in_tests_and_on_a_real_server()
-> Result<(), Box<dyn Error>> {
    let dir = scratch("wrap")?;
    fs::write(dir.join("main.mo"), WRAPPED)?;
    let tested = Command::new(env!("CARGO_BIN_EXE_mo"))
        .args(["test", "main.mo"])
        .current_dir(&dir)
        .output()?;
    assert!(
        tested.status.success(),
        "{}{}",
        String::from_utf8_lossy(&tested.stdout),
        String::from_utf8_lossy(&tested.stderr)
    );

    let (_server, port) = serve(&dir)?;
    let (head, body) = exchange(port, "/open", "")?;
    assert_eq!(
        body, "stamp",
        "the route saw the request the wrapper passed on"
    );
    assert!(head.contains("X-Stamp: outer"), "{head}");
    let (head, body) = exchange(port, "/admin/users/7", "")?;
    assert!(head.starts_with("HTTP/1.1 403"), "{head}");
    assert_eq!(body, "admins only");
    assert!(head.contains("X-Stamp: outer"), "{head}");
    let (_, body) = exchange(port, "/admin/users/7", "Authorization: Bearer secret\r\n")?;
    assert_eq!(body, "user 7");
    assert_eq!(get(port, "/hits")?, "200 4");
    Ok(())
}

#[test]
fn a_wrap_handler_of_the_wrong_shape_is_refused() -> Result<(), Box<dyn Error>> {
    let dir = scratch("wrap-shape")?;
    let check = |handler: &str| -> Result<String, Box<dyn Error>> {
        fs::write(
            dir.join("main.mo"),
            format!(
                "module Main\nuse Api\n\napi\n  wrap stamp\n  get \"/a\" a\nend\n\n{handler}\n\n\
                 fn a() : Api.Response\n  Api.text_response(200, \"a\")\nend\n"
            ),
        )?;
        let out = Command::new(env!("CARGO_BIN_EXE_mo"))
            .args(["check", "main.mo"])
            .current_dir(&dir)
            .output()?;
        assert_eq!(out.status.code(), Some(1));
        Ok(String::from_utf8(out.stderr)?)
    };
    let no_next = check(
        "fn stamp(req: Api.Request) : Api.Response\n  Api.text_response(200, req.path)\nend",
    )?;
    assert!(
        no_next.contains("error E0108: an api wrap handler must take req: Api.Request and next"),
        "{no_next}"
    );
    let stray = check(
        "fn stamp(req: Api.Request, next: fn(Api.Request) : Api.Response, id: Int) : Api.Response\n  next(req)\nend",
    )?;
    assert!(
        stray.contains("error E0108: an api wrap handler has an unsupported parameter"),
        "{stray}"
    );
    Ok(())
}
