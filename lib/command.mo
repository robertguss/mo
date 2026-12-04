## Confined subprocess execution (`Command`): explicit working-folder and program-basename
## attenuation, bounded output and deadlines, and deterministic `Command.fake` exchanges for tests.
module Command
expose Output(..),
Chunk(..),
Spec(..),
CommandError(..),
spec,
with_stdin,
run_spec,
spawn_spec,
with_env,
allow_workspace_paths,
allow_read_path,
write_stdin,
close_stdin,
in_folder,
output,
ok_output,
ok?,
replies,
run,
spawn,
kill,
wait,
poll_output

struct Output
  status: Int
  stdout: Text
  stderr: Text
end

struct Chunk
  stdout: Bytes
  stderr: Bytes
  eof: Bool
  status: Option(Int)
end

struct Spec
  cwd: Text
  program: Text
  args: List(Text)
  stdin: Option(Bytes)
end

enum CommandError
  OutsideFolder(path: Text)
  NotPermitted(program: Text)
  TimedOut
  OutputTooLarge
  SpawnFailed(reason: Text)
end

## A command specification at the root folder (`""`) for `Command.replies`.
fn spec(program: Text, args: List(Text)) : Spec
  examples
    spec("mo", ["test", "main.mo"]) ==
      Spec(cwd: "", program: "mo", args: ["test", "main.mo"], stdin: None)
  end

  Spec(cwd: "", program: program, args: args, stdin: None)
end

fn normalize_cwd(folder: Text) : Text
  trimmed = folder.drop_prefix("./") or folder
  if trimmed == ".": "" else: trimmed
end

## Narrows a `Spec` to run inside a relative subfolder (matching `cmd.within(folder)`).
fn in_folder(s: Spec, folder: Text) : Spec
  examples
    spec("git", ["status"]).in_folder("repo") ==
      Spec(cwd: "repo", program: "git", args: ["status"], stdin: None)
    spec("mo", ["check", "main.mo"]).in_folder(".") ==
      Spec(cwd: "", program: "mo", args: ["check", "main.mo"], stdin: None)
  end

  rel = normalize_cwd(folder)
  next_cwd = if s.cwd.empty?
    rel
  else if rel.empty?
    s.cwd
  else
    "#{s.cwd}/#{rel}"
  end
  Spec(cwd: next_cwd, program: s.program, args: s.args, stdin: s.stdin)
end

## Builds an `Output` with exit status, stdout, and stderr.
fn output(status: Int, stdout: Text, stderr: Text) : Output
  examples
    output(1, "", "error\n").status == 1
  end

  Output(status: status, stdout: stdout, stderr: stderr)
end

## Builds a zero-exit `Output` with `stdout` and empty `stderr`.
fn ok_output(stdout: Text) : Output
  examples
    ok_output("ok\n") == Output(status: 0, stdout: "ok\n", stderr: "")
  end

  Output(status: 0, stdout: stdout, stderr: "")
end

## True when the command exited with status 0.
fn ok?(out: Output) : Bool
  examples
    ok_output("pass").ok?
    not output(1, "", "fail").ok?
  end

  out.status == 0
end

fn encode_spec(s: Spec) : Bytes
  var parts = [
    "#{s.cwd.byte_count}:#{s.cwd}\n".bytes,
    "#{s.program.byte_count}:#{s.program}\n".bytes,
    "#{s.args.size}\n".bytes
  ]
  for arg in s.args
    parts = parts.append("#{arg.byte_count}:#{arg}\n".bytes)
  end
  if s.stdin is Some(bytes)
    parts = parts.append("#{bytes.size}:".bytes).append(bytes)
  end
  Bytes.join(parts)
end

fn encode_output(out: Output) : Bytes
  out_b = out.stdout.bytes
  err_b = out.stderr.bytes
  Bytes.join(["#{out.status}:#{out_b.size}:#{err_b.size}\n".bytes, out_b, err_b])
end

## Encodes expected `(Spec, Output)` exchanges into the `Map(Bytes, Bytes)` table `Command.fake`
## reads in tests, examples, and promises.
fn replies(exchanges: List((Spec, Output))) : Map(Bytes, Bytes)
  examples
    replies([(spec("mo", ["check", "main.mo"]), ok_output(""))]).size == 1
  end

  var table = {}
  for (s, out) in exchanges
    table = table.set(encode_spec(s), encode_output(out))
  end
  table
end

fn parse_error(raw: Text) : CommandError
  if raw.starts_with?("outside_folder:")
    OutsideFolder(path: raw.drop_prefix("outside_folder:") or raw)
  else if raw.starts_with?("not_permitted:")
    NotPermitted(program: raw.drop_prefix("not_permitted:") or raw)
  else if raw == "timed_out"
    TimedOut
  else if raw == "output_too_large"
    OutputTooLarge
  else if raw.starts_with?("spawn_failed:")
    SpawnFailed(reason: raw.drop_prefix("spawn_failed:") or raw)
  else
    SpawnFailed(reason: raw)
  end
end

fn with_stdin(spec: Spec, bytes: Bytes) : Spec
  var configured = spec
  configured.stdin = Some(bytes)
  configured
end

fn with_env(command: Command, variables: Map(Text, Text)) : Result(Command, CommandError)
  command.with_env_raw(variables).map_error(fn(reason) parse_error(reason) end)
end

fn allow_workspace_paths(command: Command, paths: List(Text)) : Result(Command, CommandError)
  command.allow_workspace_paths_raw(paths).map_error(fn(reason) parse_error(reason) end)
end

fn allow_read_path(command: Command, files: ReadFiles, path: Text) : Result(Command, CommandError)
  command.allow_read_path_raw(files, path).map_error(fn(reason) parse_error(reason) end)
end

fn run_spec(spec: Spec, command: Command, within: Duration) : Result(Output, CommandError)
  working = if spec.cwd.empty?: command else: command.within(spec.cwd)
  case spec.stdin
    None: run(working, spec.program, spec.args, within)
    Some(bytes): decode_output(working.run_stdin_raw(spec.program, spec.args, bytes, within))
  end
end

fn spawn_spec(spec: Spec, command: Command) : Result(Command.Process, CommandError)
  working = if spec.cwd.empty?: command else: command.within(spec.cwd)
  case spec.stdin
    None: spawn(working, spec.program, spec.args)
    Some(bytes): working.spawn_stdin_raw(spec.program, spec.args, bytes).map_error(fn(reason)
      parse_error(reason)
    end)
  end
end

fn write_stdin(proc: Command.Process, bytes: Bytes, within: Duration) : Result(Int, CommandError)
  proc.write_stdin_raw(bytes, within).map_error(fn(reason) parse_error(reason) end)
end

fn close_stdin(proc: Command.Process) : Result(Unit, CommandError)
  proc.close_stdin_raw.map_error(fn(reason) parse_error(reason) end)
end

## Runs `program` with `args` inside `command`'s confined folder, returning `Output` or a
## structured `CommandError` if containment, program allowlist, UTF-8, output limit, or `within`
## deadline refuses it.
fn run(command: Command, program: Text, args: List(Text), within: Duration) : Result(
  Output,
  CommandError
)
  examples
    Command.fake(replies([(spec("mo", ["test", "main.mo"]), ok_output("1 passed\n"))])).run(
      "mo",
      ["test", "main.mo"],
      5.seconds
    ) ==
      Ok(Output(status: 0, stdout: "1 passed\n", stderr: ""))
  end

  decode_output(command.run_raw(program, args, within))
end

fn decode_output(result: Result((Int, Bytes, Bytes), Text)) : Result(Output, CommandError)
  case result
    Error(raw): Error(parse_error(raw))
    Ok((status, out_b, err_b)):
      case (out_b.decode_utf8, err_b.decode_utf8)
        (Some(stdout), Some(stderr)): Ok(Output(status: status, stdout: stdout, stderr: stderr))
        _: Error(SpawnFailed(reason: "command output is not valid UTF-8"))
      end
  end
end

## Spawns `program` with `args` inside `command`'s confined folder as a supervised background
## `Command.Process` handle. Dropping a live handle kills and reaps the child automatically.
fn spawn(command: Command, program: Text, args: List(Text)) : Result(Command.Process, CommandError)
  case command.spawn_raw(program, args)
    Error(raw): Error(parse_error(raw))
    Ok(proc): Ok(proc)
  end
end

## Terminates `proc`'s process group and reaps the child process.
fn kill(proc: Command.Process) : Result(Unit, CommandError)
  case proc.kill_raw
    Error(raw): Error(parse_error(raw))
    Ok(_): Ok(Unit)
  end
end

## Waits up to `within` for `proc` to exit and returns its decoded `Output` (or `TimedOut` after
## killing and reaping the child if `within` expires first).
fn wait(proc: Command.Process, within: Duration) : Result(Output, CommandError)
  case proc.wait_raw(within)
    Error(raw): Error(parse_error(raw))
    Ok((status, out_b, err_b)):
      case (out_b.decode_utf8, err_b.decode_utf8)
        (Some(stdout), Some(stderr)): Ok(Output(status: status, stdout: stdout, stderr: stderr))
        _: Error(SpawnFailed(reason: "command output is not valid UTF-8"))
      end
  end
end

fn poll_output(proc: Command.Process, max_bytes: Int) : Result(Chunk, CommandError)
  case Command.poll_output_raw(proc, max_bytes)
    Error(tag): Error(parse_error(tag))
    Ok((out_b, err_b, eof, code)):
      status = if eof: Some(code) else: None
      Ok(Chunk(stdout: out_b, stderr: err_b, eof: eof, status: status))
  end
end

test "fake command enforces folder containment and monotonic program allowlists"
  cmd = Command.fake(
    replies([
      (spec("mo", ["test", "main.mo"]).in_folder("workspace"), ok_output("2 passed\n")),
      (spec("git", ["status", "-s"]).in_folder("workspace"), output(0, " M main.mo\n", "")),
      (spec("curl", ["https://evil.example"]).in_folder("workspace"), ok_output("nope"))
    ])
  )
  scoped = cmd.within("workspace").allow_programs(["mo", "git"])
  assert scoped.run("mo", ["test", "main.mo"], 10.seconds) ==
    Ok(Output(status: 0, stdout: "2 passed\n", stderr: ""))
  assert scoped.run("git", ["status", "-s"], 5.seconds) ==
    Ok(Output(status: 0, stdout: " M main.mo\n", stderr: ""))
  assert scoped.run("curl", ["https://evil.example"], 5.seconds) ==
    Error(NotPermitted(program: "curl"))
  assert scoped.run("../sh", ["-c", "id"], 5.seconds) == Error(NotPermitted(program: "../sh"))

  narrower = scoped.allow_programs(["mo", "curl"])
  assert narrower.run("git", ["status", "-s"], 5.seconds) == Error(NotPermitted(program: "git"))

  escaped = cmd.within("../etc")
  assert escaped.run("mo", ["check"], 5.seconds) == Error(OutsideFolder(path: "../etc"))
end

test "fake Command.spawn supports pid, alive?, wait, kill, within, allow_programs and allow_loopback"
  cmd = Command.fake(
    replies([
      (spec("mo", ["serve", "app.mo"]).in_folder("svc"), ok_output("mo serve: listening\n")),
      (spec("mo", ["test", "app.mo"]).in_folder("svc"), ok_output("3 passed\n"))
    ])
  )
  net = Network.fake({})
  scoped = cmd.within("svc").allow_programs(["mo"]).allow_loopback(net)

  assert scoped.spawn("curl", ["http://127.0.0.1:8080"]) is Error(NotPermitted(program: "curl"))

  case scoped.spawn("mo", ["test", "app.mo"])
    Error(_): assert false
    Ok(proc):
      assert proc.pid > 0
      assert proc.alive?
      assert proc.wait(5.seconds) == Ok(Output(status: 0, stdout: "3 passed\n", stderr: ""))
      assert not proc.alive?
  end

  case scoped.spawn("mo", ["serve", "app.mo"])
    Error(_): assert false
    Ok(srv):
      assert srv.alive?
      assert srv.kill() == Ok(Unit)
      assert not srv.alive?
      assert srv.wait(1.second) == Ok(Output(status: 137, stdout: "", stderr: ""))
  end
end

test "fake Command.Process.poll_output streams chunks incrementally to eof"
  cmd = Command.fake(
    replies([(spec("mo", ["stream"]).in_folder("app"), output(0, "hello world", "err!"))])
  )
  scoped = cmd.within("app").allow_programs(["mo"])
  case scoped.spawn("mo", ["stream"])
    Error(_): assert false
    Ok(proc):
      assert proc.poll_output(5) ==
        Ok(Chunk(stdout: "hello".bytes, stderr: "err!".bytes, eof: false, status: None))
      assert proc.alive?
      assert proc.poll_output(10) ==
        Ok(Chunk(stdout: " world".bytes, stderr: Bytes.empty, eof: true, status: Some(0)))
      assert not proc.alive?
      assert proc.wait(1.second) == Ok(Output(status: 0, stdout: "", stderr: ""))
  end
end

test "spec supplies binary input to fake subprocess"
  request = spec("example-tool", []).with_stdin("input".bytes)
  fake = Command.fake(replies([(request, ok_output("reply"))]))
  assert request.run_spec(fake, 1.second) == Ok(ok_output("reply"))
  assert request.spawn_spec(fake) is Ok(proc)
  assert proc.write_stdin("rest".bytes, 1.second) == Ok(4)
  assert proc.close_stdin == Ok(Unit)
  assert proc.write_stdin("too late".bytes, 1.second).error?
end
