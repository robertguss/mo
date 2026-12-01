#![forbid(unsafe_code)]

//! End-to-end integration tests for deterministic chaos: `Files.crash`, the explicit
//! chaos combinators, and `mo test --chaos` with minimal fault shrinking.

use std::error::Error;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(1);

fn mo_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_mo"))
}

fn temp_dir(tag: &str) -> Result<PathBuf, Box<dyn Error>> {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("mo-chaos-{tag}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn write_main(dir: &std::path::Path, source: &str) -> Result<PathBuf, Box<dyn Error>> {
    let sub = dir.join("app");
    fs::create_dir_all(&sub)?;
    let file = sub.join("main.mo");
    fs::write(&file, source)?;
    Ok(file)
}

fn run_mo(args: &[&str]) -> Result<std::process::Output, Box<dyn Error>> {
    Ok(Command::new(mo_bin()).args(args).output()?)
}

const CRASH_SOURCE: &str = r#"module Main

fn big_bytes() : Bytes
  var out = Bytes.zeroed(0)
  for i in 0..1024
    out = out.concat(Bytes.from_u32_be(i))
  end
  out
end

test "crash keeps synced and tears unsynced"
  files = Files.in_memory({})
  walr = files.open("wal.bin")
  case walr
    Ok(wal):
      _w = wal.write_at(0, "HEAD".bytes)
      _s = wal.sync
    Error(_e):
      assert false
  end
  big = big_bytes()
  _wb = files.write_bytes("dirty.bin", big)
  var intact = 0
  var torn = 0
  for seed in 1..21
    crashed = Files.crash(files, seed)
    case crashed.read_text("wal.bin")
      Ok(t):
        if t == "HEAD"
          intact = intact + 1
        end
      Error(_e):
        intact = intact + 0
    end
    case crashed.read_bytes("dirty.bin")
      Ok(b):
        if b != big
          torn = torn + 1
        end
      Error(_e):
        torn = torn + 1
    end
  end
  assert intact == 20
  assert torn > 0
end
"#;

const COMBINATORS_SOURCE: &str = r#"module Main

test "network chaos injects deterministic errors"
  net = Network.fake({})
  chaos1 = Network.with_chaos(net, 42, 100)
  chaos2 = Network.with_chaos(net, 42, 100)
  r1 = chaos1.connect("example.com", 80, 1.seconds)
  r2 = chaos2.connect("example.com", 80, 1.seconds)
  case r1
    Ok(_c):
      assert false
    Error(_e):
      assert true
  end
  case r2
    Ok(_c):
      assert false
    Error(_e):
      assert true
  end
end

test "sqlite chaos injects deterministic errors"
  sq = Sqlite.with_chaos(Sqlite.fake(), 42, 100)
  case sq.open("test.db")
    Ok(db):
      case db.run("CREATE TABLE t (x INTEGER)", [])
        Ok(_u):
          assert false
        Error(_e):
          assert true
      end
    Error(_e):
      assert false
  end
end

test "clock jitter is deterministic"
  c1 = Clock.with_jitter(Clock.fixed(Time.parse("2026-01-01T00:00:00Z") or stop "t"), 42, 50.milliseconds)
  c2 = Clock.with_jitter(Clock.fixed(Time.parse("2026-01-01T00:00:00Z") or stop "t"), 42, 50.milliseconds)
  assert c1.now == c2.now
  assert c1.now == c2.now
  assert c1.now == c2.now
end
"#;

const SPEC_ONLY_MAIN: &str = r#"module Main

fn main() : Int
  net = Network.fake({})
  _c = Network.with_chaos(net, 42, 100)
  0
end
"#;

const FRAGILE_SOURCE: &str = r#"module Main

test "fragile sqlite handler"
  sq = Sqlite.fake()
  case sq.open("test.db")
    Ok(db):
      case db.run("CREATE TABLE t (x INTEGER)", [])
        Ok(_u):
          case db.run("INSERT INTO t VALUES (1)", [])
            Ok(_u2):
              assert true
            Error(_e):
              assert false
          end
        Error(_e):
          assert false
      end
    Error(_e):
      assert false
  end
end
"#;

#[test]
fn files_crash_catches_unsynced_writes_and_preserves_synced_writes() -> Result<(), Box<dyn Error>> {
    let dir = temp_dir("crash")?;
    let file = write_main(&dir, CRASH_SOURCE)?;
    let out = run_mo(&["test", file.to_str().ok_or("utf8")?])?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "crash test passes: {stdout} {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.contains("1 passed, 0 failed, 0 stopped"), "{stdout}");
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn explicit_chaos_combinators_network_sqlite_clock() -> Result<(), Box<dyn Error>> {
    let dir = temp_dir("combinators")?;
    let file = write_main(&dir, COMBINATORS_SOURCE)?;
    let out = run_mo(&["test", file.to_str().ok_or("utf8")?])?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "combinator tests pass: {stdout} {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.contains("3 passed, 0 failed, 0 stopped"), "{stdout}");

    let spec_file = write_main(&dir, SPEC_ONLY_MAIN)?;
    let check = run_mo(&["check", spec_file.to_str().ok_or("utf8")?])?;
    assert!(
        !check.status.success(),
        "spec-only combinator rejected in fn main"
    );
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&check.stdout),
        String::from_utf8_lossy(&check.stderr)
    );
    assert!(
        combined.contains("outside any test"),
        "spec-only diagnostic: {combined}"
    );
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn mo_test_chaos_finds_fragile_handler_and_shrinks_faults() -> Result<(), Box<dyn Error>> {
    let dir = temp_dir("fragile")?;
    let file = write_main(&dir, FRAGILE_SOURCE)?;
    let plain = run_mo(&["test", file.to_str().ok_or("utf8")?])?;
    let plain_out = String::from_utf8_lossy(&plain.stdout);
    assert!(plain.status.success(), "plain mo test passes: {plain_out}");
    assert!(
        plain_out.contains("1 passed, 0 failed, 0 stopped"),
        "{plain_out}"
    );

    let chaos = run_mo(&[
        "test",
        "--chaos",
        "--seed",
        "1",
        "--chaos-runs",
        "8",
        file.to_str().ok_or("utf8")?,
    ])?;
    let chaos_out = String::from_utf8_lossy(&chaos.stdout);
    assert!(
        !chaos.status.success(),
        "chaos run fails the fragile test: {chaos_out}"
    );
    assert!(
        chaos_out.contains("chaos seed"),
        "seed reported: {chaos_out}"
    );
    assert!(
        chaos_out.contains("minimal chaos faults (1 of"),
        "shrunk to one fault: {chaos_out}"
    );
    assert!(
        chaos_out.contains("Sqlite.run"),
        "fault kind reported: {chaos_out}"
    );
    assert!(
        chaos_out.contains("reproduce: mo test --chaos --seed"),
        "reproducer printed: {chaos_out}"
    );
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}
