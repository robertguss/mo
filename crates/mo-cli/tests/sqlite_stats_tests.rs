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

#[test]
fn sqlite_real_and_in_memory_cover_all_value_types_authorizer_and_errors()
-> Result<(), Box<dyn Error>> {
    let mo = env!("CARGO_BIN_EXE_mo");
    let dir = temp_dir("real-and-auth")?;
    let main_mo = dir.join("main.mo");
    fs::write(
        &main_mo,
        r##"module Main

fn must_ok[A, E](res: Result(A, E)) : A
  case res
    Ok(v): v
    Error(_): stop "unexpected sqlite error"
  end
end

fn exercise_db(db: Sqlite.Database) : Unit
  _ = must_ok(
    db.exec_batch(
      "CREATE TABLE IF NOT EXISTS items(id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL UNIQUE, score REAL, raw BLOB, note TEXT); INSERT INTO items(name, score, raw, note) VALUES ('seed', 1.25, X'0102', NULL);"
    )
  )
  exec_res = must_ok(
    db.execute(
      "INSERT INTO items(name, score, raw, note) VALUES (?, ?, ?, ?)",
      [
        Sqlite.String("alpha"),
        Sqlite.Real(3.5),
        Sqlite.Blob("hi".bytes),
        Sqlite.Null
      ]
    )
  )
  assert exec_res.changes == 1
  assert exec_res.last_insert_rowid >= 2

  _ = must_ok(
    db.run(
      "UPDATE items SET note = ?, score = ? WHERE id = ?",
      [Sqlite.String("updated"), Sqlite.Real(4.75), Sqlite.Integer(exec_res.last_insert_rowid)]
    )
  )

  rows = must_ok(
    db.query(
      "SELECT id, name, score, raw, note FROM items ORDER BY id",
      []
    )
  )
  assert rows.columns == ["id", "name", "score", "raw", "note"]
  assert rows.rows.size == 2
  r0 = rows.rows.get(0) or []
  assert r0.get(4) == Some(Sqlite.Null)
  r1 = rows.rows.get(1) or []
  assert r1.get(1) == Some(Sqlite.String("alpha"))
  assert r1.get(2) == Some(Sqlite.Real(4.75))
  assert r1.get(3) == Some(Sqlite.Blob("hi".bytes))
  assert r1.get(4) == Some(Sqlite.String("updated"))

  assert db.run("ATTACH DATABASE ':memory:' AS extra", []) is Error(Sqlite.NotPermitted(reason: _))
  assert db.run("VACUUM INTO 'escape.db'", []) is Error(Sqlite.NotPermitted(reason: _))
  assert db.exec_batch("ATTACH DATABASE ':memory:' AS extra;") is Error(Sqlite.NotPermitted(reason: _))
  assert db.execute("INSERT INTO items(name) VALUES ('alpha')", []) is Error(Sqlite.SqlFailed(message: _))
  assert db.query("SELECT * FROM missing_table", []) is Error(Sqlite.SqlFailed(message: _))
  assert db.run("SELECT 1; SELECT 2", []) is Error(Sqlite.SqlFailed(message: _))
  assert db.run("   ", []) is Error(Sqlite.SqlFailed(message: _))
  assert db.query("SELECT ?", [Sqlite.Integer(1), Sqlite.Integer(2)]) is Error(Sqlite.SqlFailed(message: _))
  assert case db.query("SELECT 1", [])
    Ok(r): r.rows.size == 1
    else: false
  end
  Unit
end

fn main(sql: Sqlite, console: Console) : Unit
  assert sql.open("../escape.db") is Error(Sqlite.OutsideFolder(path: _))
  assert sql.open("/abs/escape.db") is Error(Sqlite.OutsideFolder(path: _))
  assert sql.open("sub/nested.db") is Error(Sqlite.SqlFailed(message: _))

  db1 = must_ok(sql.open("app.db"))
  exercise_db(db1)
  db2 = must_ok(sql.open("app.db"))
  rows = must_ok(db2.query("SELECT COUNT(*) FROM items", []))
  first_row = rows.rows.get(0) or []
  assert first_row.get(0) == Some(Sqlite.Integer(2))
  console.print("real-sqlite-ok")
end

test "in-memory and chaos sqlite exercise all value types, stats, and fault injection"
  mem = Sqlite.in_memory()
  db = must_ok(mem.open("mem.db"))
  exercise_db(db)
  assert db.stats().query_count >= 2
  assert db.stats().exec_count >= 2

  chaos = Sqlite.with_chaos(Sqlite.in_memory(), 42, 100)
  cdb = must_ok(chaos.open("c.db"))
  assert cdb.query("SELECT 1", []) is Error(Sqlite.SqlFailed(message: _))
  assert cdb.run("CREATE TABLE t(x INT)", []) is Error(Sqlite.SqlFailed(message: _))
  assert cdb.execute("CREATE TABLE t(x INT)", []) is Error(Sqlite.SqlFailed(message: _))
  assert cdb.exec_batch("CREATE TABLE t(x INT);") is Error(Sqlite.SqlFailed(message: _))
end
"##,
    )?;

    let run_out = Command::new(mo)
        .current_dir(&dir)
        .args(["run", main_mo.to_str().unwrap_or("")])
        .output()?;
    assert!(
        run_out.status.success(),
        "real sqlite mo run failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&run_out.stdout),
        String::from_utf8_lossy(&run_out.stderr),
    );
    assert_eq!(
        String::from_utf8_lossy(&run_out.stdout).trim(),
        "real-sqlite-ok"
    );

    let test_out = Command::new(mo)
        .args(["test", main_mo.to_str().unwrap_or("")])
        .output()?;
    assert!(
        test_out.status.success(),
        "in-memory sqlite mo test failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&test_out.stdout),
        String::from_utf8_lossy(&test_out.stderr),
    );

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}
