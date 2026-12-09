#![forbid(unsafe_code)]
#![cfg(unix)]

use std::error::Error;
use std::fs;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process};

const TIMEOUT: Duration = Duration::from_secs(20);
type TestResult<T> = Result<T, Box<dyn Error>>;

const MAIN: &str = r#"module Main
use AlphaMod{Alpha}
use BetaMod{Beta}
use HttpServer
use Mcp
use Process
use Web

struct AmountArg
  amount: Int
end

struct IntOut
  value: Int
end

struct TextOut
  value: Text
end

struct Ctx
  procs: Processes
  alpha: Alpha
  beta: Beta
end

fn main(http: HttpServer, procs: Processes, env: Env, alpha: Alpha, beta: Beta)
  port = (env.get("MO_PORT") or "0").to_int or 0
  srv = Mcp.server[Ctx]("offline-test", "0.1.0")
    .tool[Ctx, AmountArg, IntOut, Text](
      "advance_alpha",
      "Advance alpha",
      fn(c, a) Ok(IntOut(value: c.alpha.advance_alpha(a.amount))) end
    )
    .tool[Ctx, AmountArg, TextOut, Text](
      "fail_alpha",
      "Fail alpha",
      fn(c, a)
        case Process.spawn[Pid(Text)](c.procs, fn(inbox)
          case inbox.receive(5.seconds)
            Ok(reply):
              case reply.send(c.alpha.fail_alpha(a.amount))
                Ok(_): Unit
                Error(_): Unit
              end
            Error(_): Unit
          end
        end)
          Error(_): Error("spawn failed")
          Ok(pid):
            case Process.ask[Pid(Text), Text](c.procs, pid, 5.seconds, fn(reply) reply end)
              Ok(v): Ok(TextOut(value: v))
              Error(_): Error("actor call failed")
            end
        end
      end
    )
    .tool[Ctx, AmountArg, TextOut, Text](
      "fail_beta",
      "Fail beta",
      fn(c, a)
        case Process.spawn[Pid(Text)](c.procs, fn(inbox)
          case inbox.receive(5.seconds)
            Ok(reply):
              case reply.send(c.beta.fail_beta(a.amount))
                Ok(_): Unit
                Error(_): Unit
              end
            Error(_): Unit
          end
        end)
          Error(_): Error("spawn failed")
          Ok(pid):
            case Process.ask[Pid(Text), Text](c.procs, pid, 5.seconds, fn(reply) reply end)
              Ok(v): Ok(TextOut(value: v))
              Error(_): Error("actor call failed")
            end
        end
      end
    )
  router = Web.new[Ctx]().post("/mcp", Mcp.http_handler(srv))
  listener = case HttpServer.listen(http, HttpServer.config("127.0.0.1", port))
    Ok(l): l
    Error(e): stop "could not listen: #{e}"
  end
  case Web.serve(router, Ctx(procs: procs, alpha: alpha, beta: beta), listener, procs)
    Ok(_): Unit
    Error(e): stop "serve failed: #{e}"
  end
end

fn state_count(state: Int) : Int
  state
end

fn spin_count(state: Int) : Int
  var total = state
  for i in 0..1000
    total = total + i
  end
  total
end

fn failure_input(state: Int, _now: Time, amount: Int) : (Int, Int)
  (state, amount)
end
"#;

const ALPHA: &str = r#"module AlphaMod
expose Alpha, advance_alpha, fail_alpha

durable actor Alpha
  state Int = 10
  calls advance_alpha, fail_alpha
end

fn advance_alpha(state: Int, _now: Time, amount: Int) : (Int, Int)
  (state + amount, state + amount)
end

fn fail_alpha(state: Int, _now: Time, amount: Int) : Text
  if amount > 0
    stop "alpha rule fired"
  end
  state.to_text
end
"#;

const BETA: &str = r#"module BetaMod
expose Beta, fail_beta

durable actor Beta
  state Int = 100
  calls fail_beta
end

fn fail_beta(state: Int, _now: Time, amount: Int) : Text
  if amount > 0
    stop "beta rule fired"
  end
  state.to_text
end
"#;

struct Workspace(PathBuf);

impl Workspace {
    fn new() -> std::io::Result<Self> {
        let path = std::env::temp_dir().join(format!("mo-offline-{}", std::process::id()));
        fs::create_dir(&path)?;
        Ok(Self(path))
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct RunningChild(Child);

impl RunningChild {
    fn wait(&mut self) -> TestResult<ExitStatus> {
        let deadline = Instant::now() + TIMEOUT;
        while Instant::now() < deadline {
            if let Some(status) = self.0.try_wait()? {
                return Ok(status);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Err(format!("process {} did not exit within {TIMEOUT:?}", self.0.id()).into())
    }

    fn stop(&mut self) -> TestResult<()> {
        let pid = Pid::from_raw(i32::try_from(self.0.id())?).ok_or("missing server PID")?;
        kill_process(pid, Signal::TERM)?;
        let status = self.wait()?;
        assert!(status.success(), "server exited with {status}");
        Ok(())
    }
}

impl Drop for RunningChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn mo() -> Command {
    Command::new(env!("CARGO_BIN_EXE_mo"))
}

fn output_of(mut stream: impl Read) -> std::io::Result<String> {
    let mut text = String::new();
    stream.by_ref().take(32_768).read_to_string(&mut text)?;
    Ok(text)
}

fn run(args: &[&str], code: i32) -> TestResult<(String, String)> {
    let mut child = RunningChild(
        mo().args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?,
    );
    let status = child.wait()?;
    let stdout = output_of(child.0.stdout.take().ok_or("missing stdout")?)?;
    let stderr = output_of(child.0.stderr.take().ok_or("missing stderr")?)?;
    assert_eq!(status.code(), Some(code), "{args:?}\n{stdout}\n{stderr}");
    Ok((stdout, stderr))
}

fn ready_port(server: &mut RunningChild, path: &Path) -> TestResult<u16> {
    let deadline = Instant::now() + TIMEOUT;
    while Instant::now() < deadline {
        if let Ok(contents) = fs::read_to_string(path)
            && let Some((_, field)) = contents.split_once("\"port\":")
            && let Some(port) = field
                .trim_start()
                .split(|c: char| !c.is_ascii_digit())
                .next()
            && let Ok(port) = port.parse::<u16>()
            && port > 0
        {
            return Ok(port);
        }
        if let Some(status) = server.0.try_wait()? {
            let stderr = output_of(server.0.stderr.take().ok_or("missing server stderr")?)?;
            return Err(format!("server exited with {status}: {stderr}").into());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Err("timed out waiting for offline test server".into())
}

fn call(port: u16, tool: &str, amount: i32, expected: &str) -> TestResult<()> {
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut stream = TcpStream::connect_timeout(&address, TIMEOUT)?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    let payload = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"{tool}","arguments":{{"amount":{amount}}}}}}}"#
    );
    write!(
        stream,
        "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: application/json, text/event-stream\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    )?;
    let response = output_of(stream)?;
    assert!(response.starts_with("HTTP/1.1 200 "), "{tool}: {response}");
    assert!(response.contains(expected), "{tool}: {response}");
    Ok(())
}

fn write_program(folder: &Path, alpha: &str) -> std::io::Result<PathBuf> {
    fs::create_dir(folder)?;
    fs::write(folder.join("alpha-mod.mo"), alpha)?;
    fs::write(folder.join("beta-mod.mo"), BETA)?;
    let entry = folder.join("main.mo");
    fs::write(&entry, MAIN)?;
    Ok(entry)
}

fn query(
    file: &str,
    actor: &str,
    function: &str,
    input: &[&str],
    expected: &str,
) -> TestResult<()> {
    let mut args = vec!["query", file, function, "--actor", actor];
    args.extend_from_slice(input);
    let (stdout, stderr) = run(&args, 0)?;
    assert_eq!(stdout, expected);
    assert!(stderr.is_empty(), "{stderr}");
    Ok(())
}

fn replay(dir: &str, actor: &str, fix: &str, code: i32, expected: &[&str]) -> TestResult<()> {
    let (stdout, stderr) = run(
        &[
            "replay",
            "--data",
            dir,
            "--actor",
            actor,
            "--failure",
            "1",
            "--fix",
            fix,
        ],
        code,
    )?;
    assert!(stderr.is_empty(), "{stderr}");
    for fragment in expected {
        assert!(
            stdout.contains(fragment),
            "{actor}: missing {fragment:?}\n{stdout}"
        );
    }
    Ok(())
}

#[test]
fn offline_commands_select_the_actor_and_the_recording_source() -> TestResult<()> {
    let workspace = Workspace::new()?;
    let root = &workspace.0;
    let deployed = write_program(&root.join("deployed"), ALPHA)?;
    let data = root.join("data");
    fs::create_dir(&data)?;
    let ready = root.join("ready.json");
    let admin = root.join("admin.sock");
    let state_export = root.join("state.moex");
    let failure_export = root.join("failure.moex");
    let utf8 = |path: &Path| {
        path.as_os_str()
            .to_str()
            .map(str::to_owned)
            .ok_or("non-UTF-8 test path")
    };
    let (file, dir, socket, state, failure) = (
        utf8(&deployed)?,
        utf8(&data)?,
        utf8(&admin)?,
        utf8(&state_export)?,
        utf8(&failure_export)?,
    );

    let mut server = RunningChild(
        mo().args([
            "serve",
            &file,
            "--data",
            &dir,
            "--port",
            "0",
            "--admin-socket",
            &socket,
            "--ready-file",
        ])
        .arg(&ready)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?,
    );
    let port = ready_port(&mut server, &ready)?;
    run(
        &[
            "fetch",
            "--admin-socket",
            &socket,
            "--actor",
            "Alpha",
            "--export",
            "state",
            "--out",
            &state,
        ],
        0,
    )?;
    call(
        port,
        "advance_alpha",
        7,
        r#""structuredContent":{"value":17}"#,
    )?;
    query(
        &file,
        "Alpha",
        "state_count",
        &["--admin-socket", &socket],
        "17\n",
    )?;
    query(
        &file,
        "Beta",
        "state_count",
        &["--admin-socket", &socket],
        "100\n",
    )?;
    call(port, "fail_alpha", 2, r#""isError":true"#)?;
    call(port, "fail_beta", 3, r#""isError":true"#)?;
    run(
        &[
            "fetch",
            "--admin-socket",
            &socket,
            "--actor",
            "Beta",
            "--export",
            "failure",
            "1",
            "--out",
            &failure,
        ],
        0,
    )?;
    query(
        &file,
        "Alpha",
        "Main.failure_input",
        &["--admin-socket", &socket, "--failure", "1"],
        "(17, 2)\n",
    )?;
    server.stop()?;

    query(&file, "Alpha", "state_count", &["--export", &state], "10\n")?;
    query(
        &file,
        "Beta",
        "failure_input",
        &["--export", &failure, "--failure", "1"],
        "(100, 3)\n",
    )?;
    let (_, refusal) = run(
        &[
            "query",
            &file,
            "failure_input",
            "--actor",
            "Alpha",
            "--export",
            &failure,
            "--failure",
            "1",
        ],
        1,
    )?;
    assert!(
        refusal.starts_with("mo query: refused: handler:"),
        "{refusal}"
    );

    fs::remove_dir_all(root.join("deployed"))?;
    let revision = write_program(
        &root.join("revision"),
        &ALPHA.replace(r#"stop "alpha rule fired""#, "return state.to_text"),
    )?;
    let revision = utf8(&revision)?;
    let (stdout, refusal) = run(&["replay", "--data", &dir, "--failure", "1"], 1)?;
    assert!(stdout.is_empty());
    assert!(
        refusal.contains("error E1430:") && refusal.contains("pass `--actor NAME`"),
        "{refusal}"
    );
    replay(
        &dir,
        "Alpha",
        &revision,
        0,
        &[
            "failure 1: fail_alpha",
            "state: 17\n",
            "argument 1: 2\n",
            "outcome: reproduced",
            "verdict: verified",
        ],
    )?;
    replay(
        &dir,
        "Beta",
        &revision,
        1,
        &[
            "failure 1: fail_beta",
            "state: 100\n",
            "argument 1: 3\n",
            "outcome: reproduced",
            "verdict: not_fixed",
        ],
    )?;

    let (replay_json, replay_json_err) = run(
        &[
            "replay",
            "--data",
            &dir,
            "--actor",
            "Alpha",
            "--failure",
            "1",
            "--fix",
            &revision,
            "--json",
        ],
        0,
    )?;
    assert!(replay_json_err.is_empty(), "{replay_json_err}");
    assert!(
        replay_json.contains(r#""verdict":"verified""#)
            && replay_json.contains(r#""handler":"fail_alpha""#),
        "{replay_json}"
    );

    let (query_json, query_json_err) = run(
        &[
            "query",
            &revision,
            "state_count",
            "--actor",
            "Alpha",
            "--export",
            &state,
            "--json",
        ],
        0,
    )?;
    assert!(query_json_err.is_empty(), "{query_json_err}");
    assert!(query_json.contains("10"), "{query_json}");

    let (_, query_data_refusal) = run(
        &[
            "query",
            &revision,
            "state_count",
            "--actor",
            "Alpha",
            "--data",
            &dir,
        ],
        2,
    )?;
    assert!(
        query_data_refusal.contains("--failure"),
        "{query_data_refusal}"
    );

    let (query_data, query_data_err) = run(
        &[
            "query",
            &revision,
            "failure_input",
            "--actor",
            "Alpha",
            "--data",
            &dir,
            "--failure",
            "1",
        ],
        0,
    )?;
    assert!(query_data_err.is_empty(), "{query_data_err}");
    assert_eq!(query_data, "(17, 2)\n");

    let (_, budget_err) = run(
        &[
            "query",
            &revision,
            "spin_count",
            "--actor",
            "Alpha",
            "--export",
            &state,
            "--max-work",
            "10",
        ],
        70,
    )?;
    assert!(
        budget_err.contains("running out of work"),
        "expected max-work refusal, got: {budget_err}"
    );

    let (_, missing_fn_err) = run(
        &[
            "query",
            &revision,
            "no_such_query_fn",
            "--actor",
            "Alpha",
            "--export",
            &state,
        ],
        2,
    )?;
    assert!(
        missing_fn_err.contains("no function of that name"),
        "{missing_fn_err}"
    );

    let (hist_text, hist_err) = run(&["history", &dir, "--actor", "Alpha"], 0)?;
    assert!(hist_err.is_empty(), "{hist_err}");
    assert!(!hist_text.is_empty());

    let (hist_json, hist_json_err) = run(&["history", &dir, "--actor", "Alpha", "--json"], 0)?;
    assert!(hist_json_err.is_empty(), "{hist_json_err}");
    assert!(hist_json.trim().starts_with('{'), "{hist_json}");

    let (_, hist_missing_actor) = run(&["history", &dir], 1)?;
    assert!(
        hist_missing_actor.contains("pass `--actor NAME`"),
        "{hist_missing_actor}"
    );

    let (hist_ambig_json, _) = run(&["history", &dir, "--json"], 1)?;
    assert!(
        hist_ambig_json.contains(r#""folder":"ambiguous""#),
        "{hist_ambig_json}"
    );

    Ok(())
}
