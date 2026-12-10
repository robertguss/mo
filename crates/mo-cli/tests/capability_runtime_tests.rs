#![forbid(unsafe_code)]

use std::fs;
use std::io;
use std::path::PathBuf;
use std::process::{self, Command};
use std::sync::atomic::{AtomicU64, Ordering};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("mo-runtime-{}-{id}", process::id()));
        fs::create_dir(&path)?;
        Ok(Self(path))
    }

    fn run(&self, source: &str, expected_stdout: &str) -> io::Result<()> {
        fs::write(self.0.join("main.mo"), source)?;
        let output = Command::new(env!("CARGO_BIN_EXE_mo"))
            .current_dir(&self.0)
            .args(["run", "main.mo"])
            .output()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "mo run failed:\n{stdout}\n{stderr}"
        );
        assert_eq!(stdout, expected_stdout);
        Ok(())
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn sqlite_round_trips_bindings_and_rejects_invalid_statements() -> io::Result<()> {
    let dir = TempDir::new()?;
    dir.run(
        r#"module Main

fn main(sqlite: Sqlite, console: Console) : Unit
  assert sqlite.open("values.db") is Ok(db)
  assert db.exec_batch(
    "CREATE TABLE readings(id INTEGER PRIMARY KEY, n INTEGER, weight REAL, name TEXT, payload BLOB, note); CREATE INDEX names ON readings(name);"
  ) == Ok(Unit)
  values = [
    Sqlite.Integer(-7),
    Sqlite.Real(1.25),
    Sqlite.String("Crème d'été"),
    Sqlite.Blob("é".bytes.slice(1, 2)),
    Sqlite.Null
  ]
  assert db.execute("INSERT INTO readings(n, weight, name, payload, note) VALUES (?, ?, ?, ?, ?)", values) ==
    Ok(Sqlite.ExecResult(changes: 1, last_insert_rowid: 1))
  assert db.run("UPDATE readings SET n = ? WHERE id = ?", [Sqlite.Integer(12)]) is
    Error(Sqlite.SqlFailed(message: _))
  assert db.query("SELECT 1; SELECT 2", []) is Error(Sqlite.SqlFailed(message: _))

  assert sqlite.open("values.db") is Ok(reopened)
  assert reopened.query("SELECT n, weight, name, payload, note FROM readings WHERE id = ?", [Sqlite.Integer(1)]) ==
    Ok(Sqlite.Rows(columns: ["n", "weight", "name", "payload", "note"], rows: [values]))
  console.print("SQLite round-trip ok")
end
"#,
        "SQLite round-trip ok\n",
    )?;
    assert!(dir.0.join("values.db").is_file());
    Ok(())
}

#[test]
fn sqlite_validates_database_paths_and_executes_multi_step_triggers() -> io::Result<()> {
    let dir = TempDir::new()?;
    fs::create_dir(dir.0.join("folder.db"))?;
    fs::write(dir.0.join("notes.db"), b"human-readable notes")?;
    dir.run(
        r#"module Main

fn main(sqlite: Sqlite, console: Console) : Unit
  assert sqlite.open("folder.db") is Error(Sqlite.SqlFailed(message: "is a folder"))
  assert sqlite.open("notes.db") is Error(Sqlite.SqlFailed(message: "file is not a database"))
  assert sqlite.open("journal.db") is Ok(db)
  assert db.exec_batch(
    "CREATE TABLE events(value INTEGER UNIQUE); CREATE TABLE audit(value INTEGER);"
  ) == Ok(Unit)
  assert db.run(
    "CREATE TRIGGER journal AFTER INSERT ON events BEGIN INSERT INTO audit VALUES (new.value); INSERT INTO audit VALUES (new.value + 1); END;",
    []
  ) == Ok(Unit)
  assert db.run("/* migration note */", []) == Error(Sqlite.SqlFailed(message: "empty SQL statement"))
  assert db.run("INSERT INTO events VALUES (41); -- one event", []) == Ok(Unit)
  assert db.run("INSERT INTO events VALUES (41);", []) is Error(Sqlite.SqlFailed(message: _))
  assert db.query("SELECT value FROM audit ORDER BY value", []) ==
    Ok(Sqlite.Rows(columns: ["value"], rows: [[Sqlite.Integer(41)], [Sqlite.Integer(42)]]))
  console.print("SQLite journal ok")
end
"#,
        "SQLite journal ok\n",
    )?;
    assert_eq!(fs::read(dir.0.join("notes.db"))?, b"human-readable notes");
    Ok(())
}

#[test]
fn files_preserve_random_access_data_across_rename_and_read_only_handles() -> io::Result<()> {
    let dir = TempDir::new()?;
    dir.run(
        r#"module Main

fn main(files: Files, console: Console) : Unit
  assert files.make_folder("data/nested") == Ok(Unit)
  assert files.write_text("data/index.txt", "first") == Ok(Unit)
  assert files.append_text("data/index.txt", " second") == Ok(Unit)
  assert files.read_text("data/index.txt") == Ok("first second")
  assert files.write_bytes("data/nested/raw", Bytes.from_list([0, 255])) == Ok(Unit)
  assert files.read_text("data/nested/raw") == Error(FileError.NotText(path: "data/nested/raw"))
  assert files.open("data/nested/raw") is Ok(writer)
  assert writer.lock_exclusive == Ok(Unit)
  assert writer.write_at(4, Bytes.from_list([9, 8])) == Ok(Unit)
  assert writer.truncate(5) == Ok(Unit)
  assert writer.sync == Ok(Unit)
  assert writer.unlock == Ok(Unit)
  assert files.rename("data/nested/raw", "data/record") == Ok(Unit)
  assert files.read_bytes("data/nested/raw") == Error(FileError.NotFound(path: "data/nested/raw"))
  assert files.read_only.open("data/record") is Ok(reader)
  assert reader.lock_shared == Ok(Unit)
  assert reader.size == Ok(5)
  assert reader.read_at(1, 9) == Ok(Bytes.from_list([255, 0, 0, 9]))
  assert reader.read_at(5, 1) == Ok(Bytes.empty)
  assert reader.write_at(0, Bytes.empty) == Error(FileError.NotAllowed(path: "data/record"))
  assert reader.truncate(0) == Error(FileError.NotAllowed(path: "data/record"))
  assert reader.sync == Error(FileError.NotAllowed(path: "data/record"))
  assert reader.lock_exclusive == Error(FileError.NotAllowed(path: "data/record"))
  assert reader.unlock == Ok(Unit)
  assert files.stat("data/record") is Ok(info)
  assert info.kind == "file" and info.size == 5
  confined = files.within("data")
  assert confined.walk(".") == Ok([
    Entry(name: "index.txt", kind: EntryKind.File),
    Entry(name: "nested", kind: EntryKind.Folder),
    Entry(name: "record", kind: EntryKind.File)
  ])
  assert confined.rename("record", "nested") == Error(FileError.Failed(path: "nested", reason: "is a folder"))
  assert confined.rename("absent", "unused") == Error(FileError.NotFound(path: "absent"))
  assert confined.copy("record", "nested/copy") == Ok(Unit)
  assert confined.read_only.walk("nested") == Ok([Entry(name: "copy", kind: EntryKind.File)])
  assert confined.rename("nested/copy", "index.txt") == Ok(Unit)
  assert confined.read_bytes("index.txt") == Ok(Bytes.from_list([0, 255, 0, 0, 9]))
  assert files.remove_folder("data/nested") == Ok(Unit)
  assert files.remove("data/index.txt") == Ok(Unit)
  assert files.list("data") == Ok(["record"])
  console.print("File lifecycle ok")
end
"#,
        "File lifecycle ok\n",
    )?;
    assert_eq!(fs::read(dir.0.join("data/record"))?, [0, 255, 0, 0, 9]);
    Ok(())
}

#[test]
fn command_process_streams_input_and_polls_both_outputs_through_eof() -> io::Result<()> {
    if !mo_host::confine::can_confine() {
        return Ok(());
    }
    let dir = TempDir::new()?;
    dir.run(
        r#"module Main
use Command

fn drain(proc: Command.Process, clock: Clock) : Unit
  var stdout = Bytes.empty
  var stderr = Bytes.empty
  for _ in 0..500
    assert proc.poll_output(3) is Ok(chunk)
    assert chunk.stdout.size <= 3 and chunk.stderr.size <= 3
    stdout = stdout.concat(chunk.stdout)
    stderr = stderr.concat(chunk.stderr)
    if chunk.eof
      assert chunk.status == Some(7)
      assert stdout == "hello world".bytes
      assert stderr == "fixture stderr".bytes
      return Unit
    end
    assert chunk.status == None
    clock.sleep(10.milliseconds)
  end
  stop "child did not finish"
end

fn main(console: Console, command: Command, clock: Clock) : Unit
  cmd = command.allow_programs(["sh"])
  spec = Command.spec("sh", [
    "-c",
    "while IFS= read -r line; do printf '%s' \"$line\"; done; printf 'fixture stderr' >&2; exit 7"
  ]).with_stdin("hello ".bytes)
  assert spec.spawn_spec(cmd) is Ok(proc)
  assert proc.poll_output(3) ==
    Ok(Command.Chunk(stdout: Bytes.empty, stderr: Bytes.empty, eof: false, status: None))
  assert proc.write_stdin("world\n".bytes, 5.seconds) == Ok(6)
  assert proc.close_stdin == Ok(Unit)

  drain(proc, clock)
  assert proc.poll_output(3) ==
    Ok(Command.Chunk(stdout: Bytes.empty, stderr: Bytes.empty, eof: true, status: Some(7)))
  assert proc.wait(5.seconds) == Ok(Command.Output(status: 7, stdout: "", stderr: ""))
  console.print("Command streams ok")
end
"#,
        "Command streams ok\n",
    )
}

#[test]
fn spawn_does_not_inherit_an_unrelated_local_closure_capture() -> io::Result<()> {
    let dir = TempDir::new()?;
    fs::write(
        dir.0.join("main.mo"),
        r#"module Main
use Process as P
fn local(inbox: Mailbox(Int), work: fn(Mailbox(Int)) : Unit)
  work(inbox)
end
fn run(p: Processes, a: Mailbox(Int), b: Mailbox(Int)) : Result(Pid(Int), P.SpawnError)
  local(a, fn(x)
    x.close
    b.close
  end)
  P.spawn[Int](p, fn(x) x.close end)
end
fn main(p: Processes)
  (_, a) = Processes.open_mailbox[Int](p, 1) or stop "a"
  (_, b) = Processes.open_mailbox[Int](p, 1) or stop "b"
  _ = run(p, a, b) or stop "spawn"
end
"#,
    )?;
    let output = Command::new(env!("CARGO_BIN_EXE_mo"))
        .current_dir(&dir.0)
        .args(["emit", "main.mo", "-o", "main.bc"])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[test]
fn process_and_network_cases_survive_lowering_under_aliases() -> io::Result<()> {
    TempDir::new()?.run(
        r#"module Main
use Process as P
fn main()
  a = P.Dead
  b = P.NotAlive
  c = P.TimedOut
  d = P.AskTimedOut
  assert a is P.Dead
  assert b is P.NotAlive
  assert d is P.AskTimedOut
  assert (case c
    P.TimedOut: P.Closed
    P.Closed: P.TimedOut
  end) is P.Closed
  assert (case Network.Closed
    Network.Closed: Network.TimedOut
    else: Network.Closed
  end) is Network.TimedOut
end
"#,
        "",
    )
}
