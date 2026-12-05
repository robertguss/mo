#![forbid(unsafe_code)]
#![cfg(unix)]

use std::error::Error;
use std::fs;
use std::path::PathBuf;
use std::process::{self, Command};

use mo_def::limits::MO_LIMIT_COMMAND_OUTPUT_BYTES;
use rustix::io::Errno;
use rustix::process::{Pid, test_kill_process};

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn command_reports_closed_input_and_preserves_terminal_errors() -> Result<(), Box<dyn Error>> {
    if !mo_host::confine::can_confine() {
        return Ok(());
    }

    let path = std::env::temp_dir().join(format!("mo-command-lifecycle-{}", process::id()));
    fs::create_dir(&path)?;
    let dir = TempDir(path);
    fs::write(
        dir.0.join("main.mo"),
        r##"module Main
use Command

fn verify_closed_stdin(cmd: Command) : Unit
  request = Command.spec("sh", ["-c", "IFS= read -r line; printf '%s' \"$line\""])
    .with_stdin("initial".bytes)
  assert request.spawn_spec(cmd) is Ok(proc)
  assert proc.close_stdin == Ok(Unit)
  assert proc.close_stdin == Ok(Unit)
  assert proc.write_stdin("late".bytes, 1.second) == Error(Command.SpawnFailed(reason: "stdin is closed"))
  expected = Ok(Command.output(0, "initial", ""))
  assert proc.wait(5.seconds) == expected
  assert proc.wait(5.seconds) == expected
end

fn timeout_child(cmd: Command) : Int
  request = Command.spec("sh", ["-c", "IFS= read -r line"]).with_stdin(Bytes.empty)
  assert request.spawn_spec(cmd) is Ok(proc)
  assert proc.alive?
  assert proc.wait(100.milliseconds) == Error(Command.TimedOut)
  assert not proc.alive?
  assert proc.wait(5.seconds) == Error(Command.TimedOut)
  assert proc.poll_output(1) == Error(Command.TimedOut)
  proc.pid
end

fn excess_output_child(cmd: Command, width: Text) : Int
  assert cmd.spawn("sh", ["-c", "printf '%0*d' \"$1\" 0 >&2", "sh", width]) is Ok(proc)
  assert proc.wait(5.seconds) == Error(Command.OutputTooLarge)
  assert not proc.alive?
  assert proc.poll_output(1) == Error(Command.OutputTooLarge)
  proc.pid
end

fn main(args: Args, console: Console, cmd: Command) : Unit
  width = args.list.get(0) or stop "missing output limit"
  sh = cmd.allow_programs(["sh"])
  verify_closed_stdin(sh)
  timed_out = timeout_child(sh)
  too_large = excess_output_child(sh, width)
  console.print("#{timed_out}")
  console.print("#{too_large}")
end
"##,
    )?;
    let output = Command::new(env!("CARGO_BIN_EXE_mo"))
        .current_dir(&dir.0)
        .args(["run", "main.mo"])
        .arg((MO_LIMIT_COMMAND_OUTPUT_BYTES + 1).to_string())
        .output()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "mo run failed:\n{stdout}\n{stderr}"
    );
    let pids = stdout
        .lines()
        .map(str::parse)
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(pids.len(), 2);
    for raw in pids {
        let pid = Pid::from_raw(raw).ok_or("invalid child PID")?;
        assert_eq!(
            test_kill_process(pid),
            Err(Errno::SRCH),
            "child {raw} survived"
        );
    }
    Ok(())
}
