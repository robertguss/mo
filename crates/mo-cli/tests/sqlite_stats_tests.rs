use std::error::Error;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use mo_def::limits::MO_LIMIT_SQL_STATS_STATEMENTS;

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn temp_dir(tag: &str) -> Result<PathBuf, Box<dyn Error>> {
    let n = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("mo-sqlite-stats-{tag}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

#[test]
fn sqlite_stats_tracks_web_route_queries_and_catches_n_plus_1() -> Result<(), Box<dyn Error>> {
    let mo = env!("CARGO_BIN_EXE_mo");
    let dir = temp_dir("n-plus-1")?;
    let main_mo = dir.join("main.mo");
    fs::write(
        &main_mo,
        r##"module Main
use HttpServer
use Web

struct ItemRow
  id: Int
  title: Text
end

struct App
  sql: Sqlite
end

fn must_ok(res: Result(A, E)) : A
  case res
    Ok(v): v
    Error(_): stop "unexpected sqlite error"
  end
end

fn expect_max_queries(db: Sqlite.Database, max_queries: Int) : Bool
  db.stats().query_count <= max_queries
end

fn handle_batched(app: App, _wctx: Web.Context) : HttpServer.Response
  db = must_ok(app.sql.open("app.db"))
  rows = must_ok(db.query("SELECT id, title FROM items ORDER BY id", []))
  HttpServer.text(200, "#{rows.rows.size}")
end

fn handle_n_plus_1(app: App, _wctx: Web.Context) : HttpServer.Response
  db = must_ok(app.sql.open("app.db"))
  ids = must_ok(db.query("SELECT id FROM items ORDER BY id", []))
  var count = 0
  for r in ids.rows
    id_cell = r.get(0) or Sqlite.Integer(0)
    _detail = must_ok(db.query("SELECT title FROM items WHERE id = ?", [id_cell]))
    count = count + 1
  end
  HttpServer.text(200, "#{count}")
end

fn build_router() : Web.Router(App)
  Web.new[App]().get("/items/batched", handle_batched).get("/items/n-plus-1", handle_n_plus_1)
end

test "N+1 query budget catches per-row loop and passes batched query across Web.handle"
  sql = Sqlite.in_memory()
  db = must_ok(sql.open("app.db"))
  _ = must_ok(
    db.run(
      "CREATE TABLE items(id INTEGER PRIMARY KEY AUTOINCREMENT, title TEXT NOT NULL, secret TEXT NOT NULL)",
      []
    )
  )
  for i in 1..6
    _ = must_ok(
      db.execute(
        "INSERT INTO items(title, secret) VALUES (?, ?)",
        [Sqlite.String("item-#{i}"), Sqlite.String("bound-secret-#{i}-xyz")]
      )
    )
  end

  router = build_router()
  app = App(sql: sql)

  db.reset_stats()
  res_batched = Web.handle(router, app, HttpServer.get("/items/batched"))
  assert res_batched.status == 200
  assert res_batched.body_text == Some("5")
  assert expect_max_queries(db, 2)
  assert db.stats().query_count == 1
  assert db.stats().exec_count == 0
  assert db.stats().statements == ["SELECT id, title FROM items ORDER BY id"]

  db.reset_stats()
  res_naive = Web.handle(router, app, HttpServer.get("/items/n-plus-1"))
  assert res_naive.status == 200
  assert res_naive.body_text == Some("5")
  assert db.stats().query_count == 6
  assert not expect_max_queries(db, 2)
  for stmt in db.stats().statements
    assert not stmt.contains?("bound-secret-")
  end
end
"##,
    )?;

    let out = Command::new(mo).arg("test").arg(&main_mo).output()?;
    assert!(
        out.status.success(),
        "expected mo test to succeed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn sqlite_stats_rejected_in_main_and_on_real_database_at_runtime() -> Result<(), Box<dyn Error>> {
    let mo = env!("CARGO_BIN_EXE_mo");
    let dir = temp_dir("reject")?;

    let direct_main = dir.join("direct.mo");
    fs::write(
        &direct_main,
        r#"module Direct

fn main(sql: Sqlite)
  case sql.open("prod.db")
    Ok(db):
      _ = db.stats()
      Unit
    Error(_): Unit
  end
end
"#,
    )?;
    let check_out = Command::new(mo).arg("check").arg(&direct_main).output()?;
    assert_eq!(check_out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&check_out.stderr);
    assert!(
        stderr.contains("E0098"),
        "expected E0098 when calling db.stats() in main, got:\n{stderr}"
    );

    let indirect_main_dir = temp_dir("indirect-main-reject")?;
    let indirect_main = indirect_main_dir.join("main.mo");
    fs::write(
        &indirect_main,
        r##"module Main

fn inspect_helper(db: Sqlite.Database) : Int
  db.stats().query_count
end

fn main(sql: Sqlite, console: Console)
  case sql.open("real.db")
    Ok(db):
      n = inspect_helper(db)
      console.print("#{n}")
    Error(_):
      console.print("open failed")
  end
end
"##,
    )?;
    let check_indirect = Command::new(mo).arg("check").arg(&indirect_main).output()?;
    assert_eq!(
        check_indirect.status.code(),
        Some(1),
        "expected compile-time rejection of indirect db.stats() from main"
    );
    assert!(
        String::from_utf8_lossy(&check_indirect.stderr).contains("E0098"),
        "stderr:\n{}",
        String::from_utf8_lossy(&check_indirect.stderr)
    );

    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&indirect_main_dir);
    Ok(())
}

#[test]
fn sqlite_stats_caps_history_without_losing_counts() -> Result<(), Box<dyn Error>> {
    let dir = temp_dir("bounded-history")?;
    let main = dir.join("main.mo");
    let limit = MO_LIMIT_SQL_STATS_STATEMENTS;
    fs::write(
        &main,
        format!(
            r#"module Main

test "statement history is bounded, and reset drops the history"
  db = case Sqlite.in_memory().open(":memory:")
    Ok(db): db
    Error(_): stop "open failed"
  end
  for _i in 0..{limit}
    assert db.query("SELECT 1", []) is Ok(_)
  end
  assert db.query("SELECT 2", []) is Ok(_)
  assert db.stats().query_count == {limit} + 1
  assert db.stats().statements.size == {limit}
  assert db.stats().statements.get({limit} - 1) == Some("SELECT 1")
  db.reset_stats()
  assert db.stats().query_count == 0
  assert db.stats().statements.empty?
end
"#
        ),
    )?;
    let out = Command::new(env!("CARGO_BIN_EXE_mo"))
        .arg("test")
        .arg(&main)
        .output()?;
    assert!(
        out.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}
