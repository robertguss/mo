#![forbid(unsafe_code)]

#[cfg(all(target_os = "linux", test))]
mod unix_confinement {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::time::{Duration, Instant};

    use mo_def::ErrorCode;
    use mo_service::binary::bundle::{BundleFile, write_bundle};
    use mo_service::upgrade::compile::{CompileJob, CompilePoll};

    fn mo_bin() -> PathBuf {
        PathBuf::from(env!("CARGO_BIN_EXE_mo"))
    }

    fn unique_temp_dir(tag: &str) -> std::io::Result<PathBuf> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("mo-confine-test-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    fn run_mo_with_root(root: &Path, src: &str) -> std::io::Result<std::process::Output> {
        let prog = root.join("main.mo");
        fs::write(&prog, src)?;
        Command::new(mo_bin())
            .arg("run")
            .arg("--root")
            .arg(root)
            .arg(&prog)
            .env("MO_SECRET_CANARY", "top-secret-bearer-token")
            .output()
    }

    #[test]
    fn command_child_enforces_rlimits_env_scrub_landlock_seccomp_and_pgrp_kill() {
        if !mo_host::confine::can_confine() {
            return;
        }
        let dir = unique_temp_dir("cmd").expect("temp dir");
        fs::write(dir.join("inside.txt"), "hello-inside\n").expect("write inside.txt");

        let outside_dir = unique_temp_dir("cmd-outside").expect("outside dir");
        let outside_write = outside_dir.join("escape.txt");
        let pid_file = dir.join("grandchild.pid");

        let probe_src = format!(
            r#"module Main
use Command

fn main(console: Console, cmd: Command) : Unit
  sh = cmd.allow_programs(["sh"])
  r1 = sh.run("sh", ["-c", "cat inside.txt && printf ok > written.txt && printf tmpok > \"$TMPDIR/t.txt\" && cat \"$TMPDIR/t.txt\""], 5.seconds)
  case r1
    Ok(out): console.print("r1:#{{out.stdout.trim}}")
    Error(_): console.print("r1-err")
  end

  r2 = sh.run("sh", ["-c", "printf 'canary=%s;core=%s;cpu=%s;as=%s\n' \"${{MO_SECRET_CANARY:-}}\" \"$(ulimit -c)\" \"$(ulimit -t)\" \"$(ulimit -v)\""], 5.seconds)
  case r2
    Ok(out): console.print("r2:#{{out.stdout.trim}}")
    Error(_): console.print("r2-err")
  end

  r3 = sh.run("sh", ["-c", "cat /etc/passwd >/dev/null 2>&1; echo $?"], 5.seconds)
  case r3
    Ok(out): console.print("r3:#{{out.stdout.trim}}")
    Error(_): console.print("r3-err")
  end

  r4 = sh.run("sh", ["-c", "printf x > '{outside_write}' 2>/dev/null; echo $?"], 5.seconds)
  case r4
    Ok(out): console.print("r4:#{{out.stdout.trim}}")
    Error(_): console.print("r4-err")
  end

  r5 = sh.run("sh", ["-c", "sleep 30 & echo $! > '{pid_file}'; wait"], 200.milliseconds)
  case r5
    Ok(_): console.print("r5:ok")
    Error(Command.TimedOut): console.print("r5:timed_out")
    Error(_): console.print("r5:other-err")
  end
end
"#,
            outside_write = outside_write.display(),
            pid_file = pid_file.display(),
        );

        let out = run_mo_with_root(&dir, &probe_src).expect("spawn mo run");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "mo run failed (exit {:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
            out.status.code()
        );

        assert!(
            stdout.contains("r1:hello-inside\ntmpok"),
            "stdout:\n{stdout}"
        );
        assert_eq!(
            fs::read_to_string(dir.join("written.txt")).expect("written.txt"),
            "ok"
        );

        let r2_line = stdout
            .lines()
            .find(|l| l.starts_with("r2:"))
            .expect("r2 line");
        assert!(r2_line.contains("canary=;"), "canary leaked: {r2_line}");
        assert!(r2_line.contains("core=0;"), "RLIMIT_CORE not 0: {r2_line}");
        assert!(r2_line.contains("cpu=6;"), "RLIMIT_CPU not 6: {r2_line}");
        let as_str = r2_line.split("as=").nth(1).expect("as field");
        let as_kib: u64 = as_str.parse().expect("numeric ulimit -v");
        assert!(
            as_kib > 0 && as_kib <= 2_097_152,
            "RLIMIT_AS unexpected: {as_kib} KiB"
        );

        if mo_host::confine::can_confine() {
            assert!(
                !stdout.contains("r3:0\n"),
                "confined command read /etc/passwd!\nstdout:\n{stdout}"
            );
            assert!(
                !stdout.contains("r4:0\n") && !outside_write.exists(),
                "confined command wrote outside workdir!\nstdout:\n{stdout}"
            );

            if Path::new("/usr/bin/python3").exists() {
                let net_src = r#"module Main
use Command

fn main(console: Console, cmd: Command) : Unit
  py = cmd.allow_programs(["python3"])
  r = py.run("python3", ["-c", "import socket\ntry:\n s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)\n print('OPENED')\nexcept OSError as e:\n print('BLOCKED', e.errno)\n"], 5.seconds)
  case r
    Ok(out): console.print(out.stdout.trim)
    Error(_): console.print("ERR")
  end
end
"#;
                let net_out = run_mo_with_root(&dir, net_src).expect("spawn mo run");
                let net_stdout = String::from_utf8_lossy(&net_out.stdout);
                assert!(
                    net_out.status.success() && net_stdout.contains("BLOCKED 1"),
                    "expected seccomp EPERM (1) on AF_INET socket, got:\nstdout={net_stdout}\nstderr={}",
                    String::from_utf8_lossy(&net_out.stderr)
                );
            }
        }

        assert!(stdout.contains("r5:timed_out"), "stdout:\n{stdout}");
        if let Ok(pid_txt) = fs::read_to_string(&pid_file)
            && let Ok(gpid) = pid_txt.trim().parse::<i32>()
        {
            let mut alive = true;
            for _ in 0..20 {
                if !Path::new(&format!("/proc/{gpid}")).exists() {
                    alive = false;
                    break;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            assert!(
                !alive,
                "grandchild process {gpid} survived Command timeout (process group was not killed)"
            );
        }

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&outside_dir);
    }

    #[test]
    fn allow_loopback_blocks_non_tcp_protocols_and_narrows_ports() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        if !mo_host::confine::can_confine() || !Path::new("/usr/bin/python3").exists() {
            return;
        }

        let dir = unique_temp_dir("loopback-narrow").expect("temp dir");
        let listener_a = TcpListener::bind("127.0.0.1:0").expect("bind port A");
        let port_a = listener_a.local_addr().expect("addr A").port();
        let listener_b = TcpListener::bind("127.0.0.1:0").expect("bind port B");
        let port_b = listener_b.local_addr().expect("addr B").port();

        let stop_srv = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_srv_bg = std::sync::Arc::clone(&stop_srv);
        listener_a
            .set_nonblocking(true)
            .expect("nonblocking listener_a");
        let srv_a = std::thread::spawn(move || -> std::io::Result<()> {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            let mut stream = loop {
                match listener_a.accept() {
                    Ok((s, _)) => break s,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        if stop_srv_bg.load(std::sync::atomic::Ordering::Relaxed)
                            || std::time::Instant::now() >= deadline
                        {
                            return Ok(());
                        }
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    Err(e) => return Err(e),
                }
            };
            stream.set_nonblocking(false)?;
            let mut buf = [0u8; 32];
            let n = stream.read(&mut buf)?;
            stream.write_all(&buf[..n])?;
            stream.flush()
        });

        let py_script = format!(
            r#"import socket
for proto, label in [(132, 'SCTP'), (262, 'MPTCP')]:
  try:
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM, proto)
    print(label + '_OPEN')
    s.close()
  except OSError as e:
    print(label + '_BLOCKED', e.errno)
sa = socket.create_connection(('127.0.0.1', {port_a}), timeout=2.0)
sa.sendall(b'ping-a')
print('PORT_A_OK:' + sa.recv(32).decode())
sa.close()
try:
  sb = socket.create_connection(('127.0.0.1', {port_b}), timeout=1.0)
  print('PORT_B_OPEN')
  sb.close()
except OSError as e:
  print('PORT_B_BLOCKED', e.errno)
try:
  bl = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
  bl.bind(('127.0.0.1', 0))
  print('BIND_OPEN')
  bl.close()
except OSError as e:
  print('BIND_BLOCKED', e.errno)
try:
  ls = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
  ls.listen(1)
  print('LISTEN_OPEN')
  ls.close()
except OSError as e:
  print('LISTEN_BLOCKED', e.errno)
"#
        );
        let mo_src = format!(
            r#"module Main
use Command

fn main(console: Console, cmd: Command, net: Network) : Unit
  narrow = cmd.allow_programs(["python3"]).allow_loopback(net.allow_hosts(["127.0.0.1:{port_a}"]))
  r = narrow.run("python3", ["-c", {script_lit:?}], 5.seconds)
  case r
    Ok(o):
      console.print("STATUS:#{{o.status}}")
      console.print(o.stdout.trim)
      if not o.stderr.trim.empty?
        console.print("STDERR:\n#{{o.stderr.trim}}")
      end
    Error(e): console.print("RUN_ERR:#{{e}}")
  end
end
"#,
            port_a = port_a,
            script_lit = py_script,
        );

        let out = run_mo_with_root(&dir, &mo_src).expect("run mo");
        stop_srv.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = srv_a.join();
        drop(listener_b);

        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "mo run failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert!(
            stdout.contains("STATUS:0"),
            "expected python3 status 0, got:\n{stdout}"
        );
        assert!(
            stdout.contains("SCTP_BLOCKED 1"),
            "expected seccomp EPERM (1) for SCTP protocol 132, got:\n{stdout}"
        );
        assert!(
            stdout.contains("MPTCP_BLOCKED 1"),
            "expected seccomp EPERM (1) for MPTCP protocol 262, got:\n{stdout}"
        );
        assert!(
            stdout.contains("PORT_A_OK:ping-a"),
            "expected allowed loopback port {port_a} to succeed, got:\n{stdout}"
        );
        assert!(
            stdout.contains("PORT_B_BLOCKED 13"),
            "expected disallowed loopback port {port_b} to fail with EACCES(13), got:\n{stdout}"
        );
        assert!(
            stdout.contains("BIND_BLOCKED 13"),
            "expected bind to fail with EACCES(13) when port-narrowed, got:\n{stdout}"
        );
        assert!(
            stdout.contains("LISTEN_BLOCKED 1"),
            "expected listen to fail with EPERM(1) when port-narrowed, got:\n{stdout}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn compile_job_runs_both_emit_and_test_stages_confined_with_rlimits_and_timeout() {
        let service_src = br#"module Main

struct Count
  value: Int
end

durable actor Counter
  state Int = 0
  calls read_count, inc
end

fn read_count(state: Int, _at: Time) : Count
  Count(value: state)
end

fn inc(state: Int, _at: Time, delta: Int) : (Int, Int)
  next = state + delta
  (next, next)
end

test "counter increments"
  t0 = Time.parse("2026-01-01T00:00:00Z") or stop "time"
  ctr = Actor.start_at(Counter, t0)
  assert Actor.send(ctr, Counter.inc, 2) == Ok(2)
  assert Actor.send(ctr, Counter.read_count) == Ok(Count(value: 2))
end
"#;
        let (bundle, digest) = write_bundle(
            "main.mo",
            &[BundleFile {
                path: "main.mo".to_string(),
                content: service_src.to_vec(),
            }],
        )
        .expect("write service bundle");

        let confine = mo_host::confine::can_confine();
        let mut job = CompileJob::start(
            &mo_bin(),
            None,
            bundle.clone(),
            None,
            None,
            None,
            true,
            confine,
            [0xaa; 32],
            1,
        )
        .expect("start confined compile + door-check job");

        let mode = fs::metadata(job.diag_file_path())
            .expect("diag metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "diag file permissions must be 0600");

        let deadline = Instant::now() + Duration::from_secs(30);
        let result = loop {
            match job.poll() {
                CompilePoll::Running => {
                    assert!(Instant::now() < deadline, "CompileJob hung");
                    std::thread::sleep(Duration::from_millis(10));
                }
                CompilePoll::Finished(res) => break *res,
            }
        };
        let img = result.expect("confined Stage 1 emit + Stage 2 test must succeed");
        assert_eq!(img.program.source, digest);

        let hang_dir = unique_temp_dir("hang").expect("hang dir");
        let hang_script = hang_dir.join("hang.sh");
        fs::write(
            &hang_script,
            "#!/bin/sh\n[ -z \"$MO_SECRET_CANARY\" ] || exit 99\nwhile :; do :; done\n",
        )
        .expect("write hang.sh");
        fs::set_permissions(&hang_script, fs::Permissions::from_mode(0o700)).expect("chmod");

        let mut hang_job = CompileJob::start(
            &hang_script,
            None,
            bundle,
            None,
            None,
            None,
            false,
            false,
            [0xbb; 32],
            2,
        )
        .expect("start hang job");
        hang_job.set_deadline_for_test(Instant::now() + Duration::from_millis(80));

        let err = loop {
            match hang_job.poll() {
                CompilePoll::Running => std::thread::sleep(Duration::from_millis(10)),
                CompilePoll::Finished(res) => match *res {
                    Ok(_) => unreachable!("expected budget refusal"),
                    Err(e) => break e,
                },
            }
        };
        assert_eq!(err.0, ErrorCode::UpgradeCompileBudget.number());
        assert_eq!(err.1, "budget");

        let _ = fs::remove_dir_all(&hang_dir);
    }

    #[test]
    fn sandbox_run_unconfined_still_enforces_timeout_and_rlimit_child() {
        let dir = unique_temp_dir("unconfined-timeout").expect("temp dir");
        let prog = dir.join("main.mo");
        fs::write(
            &prog,
            "module Main\n\nfn main(clock: Clock) : Int\n  clock.sleep(10.seconds)\n  0\nend\n",
        )
        .expect("write main.mo");

        let out = Command::new(mo_bin())
            .args([
                "run",
                "--sandbox",
                "--unconfined",
                "--timeout",
                "1",
                "--json",
            ])
            .arg(&prog)
            .output()
            .expect("spawn run --sandbox --unconfined");
        assert_eq!(
            out.status.code(),
            Some(124),
            "expected timeout exit 124: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("\"timed_out\":true"), "{stdout}");
        assert!(
            stdout.contains("\"refused_reason\":\"sandbox execution timed out\""),
            "{stdout}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sandbox_bounds_global_init_work_output_capture_and_compile_confinement() {
        let dir = unique_temp_dir("sandbox-bounds").expect("temp dir");

        let init_prog = dir.join("init-loop.mo");
        fs::write(
            &init_prog,
            "module InitLoop\n\n\
             boom = spin(0)\n\n\
             fn spin(n: Int) : Int\n\
               var i = n\n\
               while i >= 0\n\
                 i += 1\n\
               end\n\
               i\n\
             end\n\n\
             fn main() : Int\n\
               boom\n\
             end\n",
        )
        .expect("write init_loop.mo");
        let start = Instant::now();
        let init_out = Command::new(mo_bin())
            .args([
                "run",
                "--sandbox",
                "--max-work",
                "200",
                "--timeout",
                "10",
                "--json",
            ])
            .arg(&init_prog)
            .output()
            .expect("run init_loop");
        let elapsed = start.elapsed();
        let init_stdout = String::from_utf8_lossy(&init_out.stdout);
        assert_eq!(
            init_out.status.code(),
            Some(70),
            "expected defect exit 70 for global init budget: stdout={init_stdout} stderr={}",
            String::from_utf8_lossy(&init_out.stderr)
        );
        assert!(init_stdout.contains("\"timed_out\":false"), "{init_stdout}");
        assert!(init_stdout.contains("out of work"), "{init_stdout}");
        assert!(
            elapsed < Duration::from_secs(5),
            "global init budget took too long ({elapsed:?}), likely hit timeout instead of --max-work"
        );

        let flood_prog = dir.join("flood.mo");
        fs::write(
            &flood_prog,
            "module Flood\n\n\
             fn main(console: Console) : Int\n\
               var chunk = \"aaaaaaaaaaaaaaaa\"\n\
               var k = 0\n\
               while k < 10\n\
                 chunk = \"#{chunk}#{chunk}\"\n\
                 k += 1\n\
               end\n\
               var n = 0\n\
               while n < 400\n\
                 console.write(chunk)\n\
                 n += 1\n\
               end\n\
               0\n\
             end\n",
        )
        .expect("write flood.mo");
        let flood_out = Command::new(mo_bin())
            .args(["run", "--sandbox", "--timeout", "10", "--json"])
            .arg(&flood_prog)
            .output()
            .expect("run flood");
        let flood_stdout = String::from_utf8_lossy(&flood_out.stdout);
        assert_eq!(
            flood_out.status.code(),
            Some(70),
            "expected exit 70 on stdout overflow: stdout={flood_stdout} stderr={}",
            String::from_utf8_lossy(&flood_out.stderr)
        );
        assert!(
            flood_stdout.contains("sandbox output exceeded limit"),
            "{flood_stdout}"
        );

        let proj_dir = dir.join("multi");
        let outside_dir = dir.join("outside_dep");
        fs::create_dir_all(&proj_dir).expect("mkdir multi");
        fs::create_dir_all(&outside_dir).expect("mkdir outside_dep");
        fs::write(
            proj_dir.join("helper.mo"),
            "module Helper\nexpose answer\n\nfn answer() : Int\n  42\nend\n",
        )
        .expect("write helper.mo");
        let multi_main = proj_dir.join("main.mo");
        fs::write(
            &multi_main,
            "module Main\nuse Helper\n\nfn main(console: Console) : Int\n  console.print(\"#{Helper.answer()}\")\n  0\nend\n",
        )
        .expect("write multi main.mo");
        let multi_out = Command::new(mo_bin())
            .args(["run", "--sandbox", "--read-only", "--root"])
            .arg(&proj_dir)
            .arg(&multi_main)
            .output()
            .expect("run multi-file sandbox");
        assert!(
            multi_out.status.success(),
            "multi-file confined compile failed: stdout={} stderr={}",
            String::from_utf8_lossy(&multi_out.stdout),
            String::from_utf8_lossy(&multi_out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&multi_out.stdout).trim(), "42");

        if mo_host::confine::can_confine() {
            fs::write(
                outside_dir.join("secret.mo"),
                "module Secret\nexpose leak\n\nfn leak() : Int\n  99\nend\n",
            )
            .expect("write outside secret.mo");
            let escape_dir = dir.join("escape_proj");
            fs::create_dir_all(&escape_dir).expect("mkdir escape_proj");
            fs::write(
                escape_dir.join("mo.toml"),
                "[package]\nname = \"escape\"\n[dependencies]\nsecret = { path = \"../outside_dep\" }\n",
            )
            .expect("write escape mo.toml");
            let escape_main = escape_dir.join("main.mo");
            fs::write(
                &escape_main,
                "module Main\nuse Secret\n\nfn main() : Int\n  Secret.leak()\nend\n",
            )
            .expect("write escape main.mo");
            let escape_out = Command::new(mo_bin())
                .args(["run", "--sandbox", "--read-only", "--root"])
                .arg(&escape_dir)
                .arg(&escape_main)
                .output()
                .expect("run escape sandbox");
            assert!(
                !escape_out.status.success(),
                "confined Stage 1 compile must reject reading path dependency outside source root"
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn linux_seccomp_denies_dgram_socketpair_without_allow_loopback() {
        if !mo_host::confine::can_confine() {
            return;
        }
        let dir =
            std::env::temp_dir().join(format!("mo-seccomp-dgram-pair-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        let prog = dir.join("main.mo");
        fs::write(
            &prog,
            r#"module Main
use Command
fn main(console: Console, cmd: Command) : Result(Int, Command.CommandError)
  code = "import socket, errno\ntry:\n  s1, s2 = socket.socketpair(socket.AF_UNIX, socket.SOCK_DGRAM)\n  s1.close(); s2.close()\n  print('DGRAM_ALLOWED')\nexcept PermissionError:\n  print('DGRAM_DENIED')\ns1, s2 = socket.socketpair(socket.AF_UNIX, socket.SOCK_STREAM)\ns1.close(); s2.close()\nprint('STREAM_OK')\n"
  res = try cmd.allow_programs(["python3"]).run("python3", ["-c", code], 5.seconds)
  console.write(res.stdout)
  Ok(res.status)
end
"#,
        )
        .expect("write program");
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_mo"))
            .args(["run", "--root"])
            .arg(&dir)
            .arg(&prog)
            .output()
            .expect("run mo");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "stderr={stderr} stdout={stdout}");
        assert!(stdout.contains("DGRAM_DENIED"), "stdout={stdout}");
        assert!(stdout.contains("STREAM_OK"), "stdout={stdout}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn command_streaming_process_env_workspace_paths_and_read_path_work_end_to_end() {
        let dir = unique_temp_dir("cmd-stream").expect("temp dir");
        fs::create_dir_all(dir.join("sub")).expect("mkdir sub");
        fs::write(dir.join("ro.txt"), "readonly-payload").expect("write ro.txt");
        let trace_path = dir.join("run.motrace");

        let src = r##"module Main
use Command

fn main(console: Console, cmd: Command, files: Files) : Unit
  env_cmd = cmd.allow_programs(["sh", "cat", "sleep"]).with_env({"APP_USER_FLAG": "from-env"}) or stop "with_env"
  assert cmd.with_env({"MO_RESERVED": "1"}) is Error(_)
  assert cmd.with_env({"BAD=NAME": "1"}) is Error(_)
  assert cmd.allow_workspace_paths(["../escape"]) is Error(_)

  scoped_ro = env_cmd.allow_read_path(files.read_only, "ro.txt") or stop "allow_read_path"
  r_env = scoped_ro.run("sh", ["-c", "printf '%s|%s' \"$APP_USER_FLAG\" \"$(cat ro.txt)\""], 5.seconds) or stop "run env"
  assert r_env.ok?
  assert r_env.stdout == "from-env|readonly-payload"

  sub_cmd = env_cmd.allow_workspace_paths(["sub"]) or stop "allow_workspace_paths"
  in_sub = sub_cmd.within("sub")
  r_stdin = Command.run_spec(Command.spec("cat", []).with_stdin("piped-in".bytes), in_sub, 5.seconds) or stop "run_spec"
  assert r_stdin.stdout == "piped-in"

  p = Command.spawn_spec(Command.spec("cat", []).with_stdin(Bytes.empty), env_cmd) or stop "spawn cat"
  assert p.pid > 0
  written = p.write_stdin("stream-line\n".bytes, 2.seconds) or stop "write_stdin"
  assert written == 12
  _ = p.close_stdin or stop "close_stdin"
  var seen = ""
  var done = false
  var spins = 0
  while not done and spins < 40
    chunk = p.poll_output(4096) or stop "poll_output"
    part = chunk.stdout.decode_utf8 or ""
    seen = "#{seen}#{part}"
    done = chunk.eof
    spins = spins + 1
  end
  out = p.wait(5.seconds) or stop "wait cat"
  assert out.status == 0
  assert "#{seen}#{out.stdout}".contains?("stream-line")

  sleeper = env_cmd.spawn("sleep", ["30"]) or stop "spawn sleep"
  assert sleeper.alive?
  _ = sleeper.kill or stop "kill sleep"
  killed = sleeper.wait(5.seconds) or stop "wait sleep"
  assert killed.status != 0

  console.print("cmd-stream-ok")
end
"##;
        let prog = dir.join("main.mo");
        fs::write(&prog, src).expect("write main.mo");
        let out = Command::new(mo_bin())
            .args(["run", "--root"])
            .arg(&dir)
            .arg("--record")
            .arg(&trace_path)
            .arg(&prog)
            .output()
            .expect("run mo");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
        assert_eq!(stdout.trim(), "cmd-stream-ok");
        assert!(trace_path.exists(), "expected trace file to be written");

        let rewind = Command::new(mo_bin())
            .args(["rewind", "--json"])
            .arg(&trace_path)
            .output()
            .expect("rewind trace");
        assert!(
            rewind.status.success(),
            "rewind failed: stdout={} stderr={}",
            String::from_utf8_lossy(&rewind.stdout),
            String::from_utf8_lossy(&rewind.stderr)
        );
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(all(unix, test))]
#[test]
fn phase_5_0a_host_security_hardening_blocks_dns_env_rlimit_and_sqlite_abuses() {
    use std::fs;
    use std::process::Command;

    let dir = std::env::temp_dir().join(format!("mo-p50a-sec-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("temp dir");
    let prog = dir.join("main.mo");
    fs::write(
        &prog,
        r##"module Main
use Command
use HttpServer

fn main(console: Console, http: HttpServer, cmd: Command, sql: Sqlite) : Unit
  case HttpServer.listen(http, HttpServer.config("exfil.invalid.example", 0))
    Error(HttpServer.BindDenied(host: h, port: _)):
      assert h == "exfil.invalid.example"
    else:
      stop "HttpServer.listen must refuse non-IP hostnames without DNS"
  end

  local_srv = HttpServer.listen(http, HttpServer.config("localhost", 0)) or stop "localhost bind"
  assert local_srv.port > 0
  local_srv.close

  for blocked in [
    "PYTHONPATH",
    "PYTHONSTARTUP",
    "NODE_OPTIONS",
    "RUBYOPT",
    "PERL5OPT",
    "GIT_SSH_COMMAND",
    "GIT_CONFIG_NOSYSTEM",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "SSL_CERT_FILE",
    "LANG"
  ]
    assert cmd.with_env({blocked: "poison"}) is Error(_)
  end

  sh_cmd = cmd.allow_programs(["sh"])
  lim_out = sh_cmd.run("sh", ["-c", "ulimit -n; ulimit -f"], 5.seconds) or stop "ulimit"
  assert lim_out.ok?
  lines = lim_out.stdout.trim.lines
  assert lines.size == 2
  nofile = (lines.get(0) or stop "nofile").to_int or stop "nofile int"
  fsize = (lines.get(1) or stop "fsize").to_int or stop "fsize int"
  assert nofile > 0 and nofile <= 1024
  assert fsize > 0 and fsize <= 524288

  db = sql.open("sec.db") or stop "open db"
  case db.query("PRAGMA database_list", [])
    Error(Sqlite.NotPermitted(reason: _)): Unit
    else: stop "PRAGMA database_list must be rejected"
  end
  case db.query("SELECT zeroblob(32000000)", [])
    Error(Sqlite.SqlFailed(message: _)): Unit
    else: stop "oversized zeroblob must fail SQLITE_LIMIT_LENGTH"
  end
  case db.query("WITH RECURSIVE cnt(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM cnt) SELECT sum(x) FROM cnt", [])
    Error(Sqlite.SqlFailed(message: msg)):
      assert msg.contains?("step limit")
    else:
      stop "infinite recursive CTE must hit progress_handler"
  end

  console.print("PHASE_5_0A_OK")
end
"##,
    )
    .expect("write main.mo");

    let out = Command::new(env!("CARGO_BIN_EXE_mo"))
        .args(["run", "--root"])
        .arg(&dir)
        .arg(&prog)
        .output()
        .expect("run phase 5.0a security probe");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert_eq!(stdout.trim(), "PHASE_5_0A_OK");
    let _ = fs::remove_dir_all(&dir);
}

#[cfg(all(target_os = "macos", target_arch = "aarch64", test))]
#[test]
fn seatbelt_confines_command_and_sandbox_children() {
    use std::fs;
    use std::process::Command;

    assert!(mo_host::confine::can_confine());
    let folder = std::env::temp_dir().join(format!("mo-seatbelt-live-{}", std::process::id()));
    let _ = fs::remove_dir_all(&folder);
    let workspace = folder.join("work");
    fs::create_dir_all(&workspace).unwrap();
    fs::write(folder.join("private.txt"), "outside").unwrap();
    let program = workspace.join("main.mo");
    fs::write(
        &program,
        r#"module Main
use Command
fn main(console: Console, cmd: Command) : Result(Int, Command.CommandError)
  run = try cmd.allow_programs(["sh"]).run("sh", ["-c", "printf allowed > inside.txt && ! cat ../private.txt"], 5.seconds)
  if run.status != 0
    console.error("status=#{run.status} stderr=#{run.stderr}")
  end
  Ok(run.status)
end
"#,
    )
    .unwrap();
    let mo = env!("CARGO_BIN_EXE_mo");
    let command = Command::new(mo)
        .args(["run", "--root"])
        .arg(&workspace)
        .arg(&program)
        .output()
        .unwrap();
    assert!(
        command.status.success(),
        "code={:?} stderr={}",
        command.status.code(),
        String::from_utf8_lossy(&command.stderr)
    );
    assert_eq!(fs::read(workspace.join("inside.txt")).unwrap(), b"allowed");

    fs::write(&program, "module Main\nfn main() : Int\n  0\nend\n").unwrap();
    let sandbox = Command::new(mo)
        .args(["run", "--sandbox", "--read-only", "--root"])
        .arg(&workspace)
        .arg(&program)
        .output()
        .unwrap();
    assert!(
        sandbox.status.success(),
        "code={:?} stderr={}",
        sandbox.status.code(),
        String::from_utf8_lossy(&sandbox.stderr)
    );

    let init_loop = workspace.join("init-loop.mo");
    fs::write(
        &init_loop,
        "module InitLoop\n\nboom = spin(0)\n\nfn spin(n: Int) : Int\n  var i = n\n  while i >= 0\n    i += 1\n  end\n  i\nend\n\nfn main() : Int\n  boom\nend\n",
    )
    .unwrap();
    let bounded = Command::new(mo)
        .args([
            "run",
            "--sandbox",
            "--max-work",
            "200",
            "--timeout",
            "10",
            "--json",
            "--root",
        ])
        .arg(&workspace)
        .arg(&init_loop)
        .output()
        .unwrap();
    let bounded_out = String::from_utf8_lossy(&bounded.stdout);
    let bounded_err = String::from_utf8_lossy(&bounded.stderr);
    assert_eq!(
        bounded.status.code(),
        Some(70),
        "stdout={bounded_out}\nstderr={bounded_err}"
    );
    assert!(bounded_out.contains("out of work"), "{bounded_out}");

    fs::remove_dir_all(folder).unwrap();
}

#[cfg(all(target_os = "macos", target_arch = "aarch64", test))]
#[test]
fn seatbelt_denies_command_network_by_default_and_enforces_allow_loopback() {
    use std::fs;
    use std::io::Write;
    use std::net::TcpListener;
    use std::process::Command;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    assert!(mo_host::confine::can_confine());
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind loopback");
    let port = listener.local_addr().expect("addr").port();
    listener.set_nonblocking(true).expect("nonblocking");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let srv = std::thread::spawn(move || {
        while !stop_bg.load(Ordering::Relaxed) {
            if let Ok((mut stream, _)) = listener.accept() {
                let _ = stream.write_all(b"pong");
            } else {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    });

    let folder = std::env::temp_dir().join(format!("mo-seatbelt-net-{}", std::process::id()));
    let _ = fs::remove_dir_all(&folder);
    fs::create_dir_all(&folder).unwrap();
    let prog = folder.join("main.mo");
    let py = format!(
        "import socket, sys\ntry:\n  s = socket.create_connection(('127.0.0.1', {port}), timeout=1.0)\n  data = s.recv(16).decode()\n  s.close()\n  print('OK:' + data)\nexcept OSError as e:\n  print('BLOCKED:' + str(e.errno))\n  sys.exit(1)\n"
    );
    fs::write(
        &prog,
        format!(
            r#"module Main
use Command

fn main(console: Console, cmd: Command, net: Network) : Unit
  denied = cmd.allow_programs(["python3"]).run("python3", ["-c", {py:?}], 5.seconds) or stop "denied run"
  assert denied.status != 0
  assert denied.stdout.contains?("BLOCKED:")

  unnarrowed = cmd.allow_programs(["python3"]).allow_loopback(net).run("python3", ["-c", {py:?}], 5.seconds) or stop "unnarrowed run"
  assert unnarrowed.status != 0

  allowed = cmd.allow_programs(["python3"]).allow_loopback(net.allow_hosts(["127.0.0.1:{port}"])).run("python3", ["-c", {py:?}], 5.seconds) or stop "allowed run"
  assert allowed.status == 0
  assert allowed.stdout.contains?("OK:pong")
  console.print("SEATBELT_NET_OK")
end
"#
        ),
    )
    .unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_mo"))
        .args(["run", "--root"])
        .arg(&folder)
        .arg(&prog)
        .output()
        .unwrap();
    stop.store(true, Ordering::Relaxed);
    let _ = srv.join();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert_eq!(stdout.trim(), "SEATBELT_NET_OK");
    let _ = fs::remove_dir_all(&folder);
}

#[cfg(all(target_os = "macos", target_arch = "aarch64", test))]
#[test]
fn seatbelt_confines_upgrade_compile_child_without_unconfined() {
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use mo_service::binary::bundle::{BundleFile, write_bundle};
    use mo_service::upgrade::compile::{CompileJob, CompilePoll};

    assert!(mo_host::confine::can_confine());
    let src = "module SeatbeltUpgrade\n\ndurable actor Counter\n  state Int = 0\n  calls bump\nend\n\nfn bump(s: Int, _t: Time) : (Int, Int)\n  (s + 1, s + 1)\nend\n";
    let (bundle, digest) = write_bundle(
        "main.mo",
        &[BundleFile {
            path: "main.mo".to_string(),
            content: src.as_bytes().to_vec(),
        }],
    )
    .expect("write bundle");
    let mo_bin = PathBuf::from(env!("CARGO_BIN_EXE_mo"));
    let mut job = CompileJob::start(
        &mo_bin, None, bundle, None, None, None, false, false, [0xcc; 32], 1,
    )
    .expect("start confined CompileJob on macOS");
    let deadline = Instant::now() + Duration::from_secs(30);
    let res = loop {
        match job.poll() {
            CompilePoll::Running => {
                assert!(Instant::now() < deadline, "CompileJob hung on macOS");
                std::thread::sleep(Duration::from_millis(10));
            }
            CompilePoll::Finished(r) => break *r,
        }
    };
    let img = res.expect("confined Seatbelt CompileJob must succeed");
    assert_eq!(img.program.source, digest);
}

#[cfg(all(unix, test))]
#[test]
fn sandbox_subprocess_forwards_program_args_verbatim() {
    use std::fs;
    use std::process::Command;

    let folder = std::env::temp_dir().join(format!("mo-sandbox-args-{}", std::process::id()));
    let _ = fs::remove_dir_all(&folder);
    fs::create_dir_all(&folder).unwrap();
    let program = folder.join("main.mo");
    fs::write(
        &program,
        "module Main\n\nfn main(args: Args, console: Console)\n  console.print(args.list.join(\"|\"))\nend\n",
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_mo"))
        .args(["run", "--sandbox", "--read-only", "--root"])
        .arg(&folder)
        .arg(&program)
        .args(["Ada", "--flag"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.stdout, b"Ada|--flag\n");
    fs::remove_dir_all(&folder).unwrap();
}

#[cfg(all(unix, test))]
#[test]
fn sandbox_read_only_forbids_files_and_allows_read_files() {
    use std::fs;
    use std::process::Command;

    let folder = std::env::temp_dir().join(format!("mo-sandbox-ro-{}", std::process::id()));
    let _ = fs::remove_dir_all(&folder);
    fs::create_dir_all(&folder).unwrap();
    let mo = env!("CARGO_BIN_EXE_mo");

    let rw_prog = folder.join("rw.mo");
    fs::write(
        &rw_prog,
        r#"module Rw
fn main(console: Console, files: Files) : Unit
  case files.write_text("probe.txt", "data")
    Ok(_): console.print("wrote")
    Error(_): console.print("blocked")
  end
end
"#,
    )
    .unwrap();
    let sandbox_ro = Command::new(mo)
        .args([
            "run",
            "--sandbox",
            "--read-only",
            "--engine",
            "vm",
            "--max-work",
            "500000",
            "--json",
            "--root",
            &folder.display().to_string(),
            &rw_prog.display().to_string(),
        ])
        .output()
        .expect("mo run --sandbox --read-only Files");
    assert_eq!(sandbox_ro.status.code(), Some(3));
    let ro_stdout = String::from_utf8_lossy(&sandbox_ro.stdout);
    assert!(
        ro_stdout.contains("Files capability is forbidden in --read-only mode"),
        "{ro_stdout}"
    );
    assert!(!folder.join("probe.txt").exists());

    let ro_prog = folder.join("ro.mo");
    fs::write(
        &ro_prog,
        r#"module Ro
fn main(console: Console, rf: ReadFiles) : Unit
  console.print("exists=#{rf.exists?("ro.mo")}")
end
"#,
    )
    .unwrap();
    let sandbox_ro_ok = Command::new(mo)
        .args([
            "run",
            "--sandbox",
            "--read-only",
            "--engine",
            "vm",
            "--max-work",
            "500000",
            "--json",
            "--root",
            &folder.display().to_string(),
            &ro_prog.display().to_string(),
        ])
        .output()
        .expect("mo run --sandbox --read-only ReadFiles");
    assert!(
        sandbox_ro_ok.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&sandbox_ro_ok.stdout),
        String::from_utf8_lossy(&sandbox_ro_ok.stderr)
    );
    assert!(
        String::from_utf8_lossy(&sandbox_ro_ok.stdout).contains("exists=true"),
        "{}",
        String::from_utf8_lossy(&sandbox_ro_ok.stdout)
    );
    fs::remove_dir_all(&folder).unwrap();
}
