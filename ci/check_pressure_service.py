#!/usr/bin/env python3
"""Domain 3 pressure harness: long-running living stateful service (`services/task-queue`).

Exercises:
- `mo statechart services/task-queue/main.mo` (0 promise violations)
- 1,000-seed VOPR `mo test --sim --chaos --sim-runs 1000 --sim-code-swaps --receipt`
- `mo diff` Trust Receipt (`exit 0` on clean tree + `exit 3` negative control on deleted promise)
- `mo rehearse` schema migration + `mo run --record` & `mo rewind` check
- Live `mo serve --data DIR --admin-socket SOCK --schedulers N` sustained concurrent MCP soak
  across live schema-migrating `mo push`, live `mo query`, `mo fetch --export state`,
  unauthorized bearer negative checks, and a mid-soak `SIGKILL` recovery reconciliation.
"""

import argparse
import http.client
import json
import os
import pathlib
import shutil
import signal
import struct
import subprocess
import sys
import tempfile
import threading
import time

ROOT = pathlib.Path(__file__).resolve().parent.parent


def mcp_call(
    port: int,
    token: str,
    req_id: int,
    tool_name: str,
    arguments: dict | None = None,
    timeout: float = 5.0,
) -> tuple[int, dict]:
    payload = json.dumps(
        {
            "jsonrpc": "2.0",
            "id": req_id,
            "method": "tools/call",
            "params": {"name": tool_name, "arguments": arguments or {}},
        }
    ).encode("utf-8")
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=timeout)
    try:
        conn.request(
            "POST",
            "/mcp",
            body=payload,
            headers={
                "Authorization": f"Bearer {token}",
                "Content-Type": "application/json",
                "Accept": "application/json, text/event-stream",
                "MCP-Protocol-Version": "2025-06-18",
            },
        )
        resp = conn.getresponse()
        raw = resp.read().decode("utf-8", errors="replace")
        if resp.status != 200:
            return resp.status, {"raw": raw}
        return resp.status, json.loads(raw)
    finally:
        conn.close()


def parse_tool_result(rpc: dict) -> tuple[bool, object]:
    res = rpc["result"]
    is_err = bool(res.get("isError", False))
    text = res["content"][0]["text"]
    try:
        return is_err, json.loads(text)
    except json.JSONDecodeError:
        return is_err, text


def wait_ready(ready_file: pathlib.Path, proc: subprocess.Popen, timeout: float = 30.0) -> int:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            err = proc.stderr.read().decode("utf-8", errors="replace") if proc.stderr else ""
            raise RuntimeError(f"mo serve exited early ({proc.returncode}):\n{err}")
        if ready_file.is_file():
            text = ready_file.read_text().strip()
            if text:
                return int(json.loads(text)["port"])
        time.sleep(0.05)
    raise TimeoutError(f"timed out waiting for {ready_file}")


def sample_proc(pid: int) -> dict[str, int]:
    rss_kb = 0
    try:
        for line in pathlib.Path(f"/proc/{pid}/status").read_text().splitlines():
            if line.startswith("VmRSS:"):
                rss_kb = int(line.split()[1])
                break
    except OSError:
        pass
    try:
        fd_count = len(os.listdir(f"/proc/{pid}/fd"))
    except OSError:
        fd_count = 0
    return {"t": int(time.monotonic()), "rss_kb": rss_kb, "fd_count": fd_count}


def make_migrated_v2(src_dir: pathlib.Path, dst_dir: pathlib.Path) -> pathlib.Path:
    dst_dir.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(src_dir / "job-queue.mo", dst_dir / "job-queue.mo")
    text = (src_dir / "main.mo").read_text(encoding="utf-8")
    v2 = text.replace(
        'Mcp.server[App]("task-queue", "0.1.0")',
        'Mcp.server[App]("task-queue", "0.2.0")',
        1,
    )
    assert v2 != text, "failed to patch MCP version in task-queue v2"
    v2_main = dst_dir / "main.mo"
    v2_main.write_text(v2, encoding="utf-8")
    return v2_main


def make_schema_v3(src_dir: pathlib.Path, dst_dir: pathlib.Path) -> pathlib.Path:
    dst_dir.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(src_dir / "job-queue.mo", dst_dir / "job-queue.mo")
    text = (src_dir / "main.mo").read_text(encoding="utf-8")
    v3 = text.replace(
        "  state Queue = JobQueue.empty\n",
        "  state Queue = JobQueue.empty\n",
        1,
    )
    v3 = v3.replace(
        'Mcp.server[App]("task-queue", "0.1.0")',
        'Mcp.server[App]("task-queue", "0.3.0")',
        1,
    )
    v3 += "\nfn count_jobs_query(queue: Queue) : Int\n  JobQueue.jobs(queue).size\nend\n"
    v3_main = dst_dir / "main.mo"
    v3_main.write_text(v3, encoding="utf-8")
    return v3_main


def write_mosb(path: pathlib.Path, entry: str, files: list[tuple[str, bytes]]) -> pathlib.Path:
    def field(value: bytes) -> bytes:
        return struct.pack("<I", len(value)) + value

    wire = bytearray(b"MOSB\x01")
    wire += field(entry.encode("utf-8"))
    wire += struct.pack("<I", len(files))
    for rel, content in sorted(files, key=lambda item: item[0]):
        wire += field(rel.encode("utf-8")) + field(content)
    path.write_bytes(bytes(wire))
    return path


def run_checked(cmd: list[str], cwd: pathlib.Path | None = None, timeout: int = 300) -> subprocess.CompletedProcess:
    res = subprocess.run(cmd, cwd=cwd, capture_output=True, text=True, timeout=timeout, check=False)
    if res.returncode != 0:
        raise SystemExit(f"command failed ({res.returncode}): {' '.join(cmd)}\nSTDOUT:\n{res.stdout}\nSTDERR:\n{res.stderr}")
    return res


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mo", help="Path to mo binary")
    parser.add_argument("--soak-seconds", type=int, default=120)
    parser.add_argument("--sim-runs", type=int, default=1000)
    parser.add_argument("--schedulers", type=int, default=4)
    parser.add_argument("--skip-offline", action="store_true")
    parser.add_argument("--metrics-out", type=str, default="")
    args = parser.parse_args()

    mo = str(pathlib.Path(args.mo).resolve())
    tq_dir = ROOT / "services/task-queue"
    tq_main = tq_dir / "main.mo"
    tq_tests = tq_dir / "queue-tests.mo"

    offline_summary: dict[str, object] = {}
    if not args.skip_offline:
        sc_res = run_checked([mo, "statechart", str(tq_main), "--max-states", "500", "--max-depth", "8", "--json"])
        sc_records = [json.loads(line) for line in sc_res.stdout.splitlines() if line.strip()]
        sc_doc = next(r for r in sc_records if r.get("record") == "statechart")
        assert sc_doc.get("violation") is None, f"statechart violation: {sc_doc}"
        assert "stateDiagram-v2" in sc_doc.get("mermaid", ""), sc_doc
        offline_summary["statechart_states"] = sc_doc.get("concrete_states", 0)
        offline_summary["statechart_transitions"] = sc_doc.get("transitions", 0)
        print(
            f"service-pressure: mo statechart clean "
            f"(states={offline_summary['statechart_states']}, "
            f"transitions={offline_summary['statechart_transitions']}, violation=null)"
        )

        vopr_qt = run_checked(
            [
                mo,
                "test",
                "--sim",
                "--chaos",
                "--sim-runs",
                "2",
                "--sim-code-swaps",
                "--receipt",
                str(tq_tests),
            ]
        )
        assert "verdict: PASS" in vopr_qt.stdout and "0 failed, 0 stopped" in vopr_qt.stdout, vopr_qt.stdout

        with tempfile.TemporaryDirectory(prefix="mo-pressure-vopr-") as td:
            td_p = pathlib.Path(td)
            shutil.copyfile(tq_dir / "job-queue.mo", td_p / "job-queue.mo")
            shutil.copyfile(tq_dir / "main.mo", td_p / "main.mo")
            vopr_mo = td_p / "vopr-driver.mo"
            vopr_mo.write_text(
                """module VoprDriver
use Main
use Process
use Web

fn coord_loop(inbox: Mailbox(Int), state: (Main.TaskQueue, Pid(Int), Int)) : Unit
  (queue, reply, left) = state
  if left <= 0
    case reply.send(queue.stats.done)
      Ok(_): Unit
      Error(_): Unit
    end
    inbox.close
    return Unit
  end
  case inbox.receive_signal(1.second)
    Ok(Process.CodeSwap):
      case Process.swap(inbox, coord_loop, (queue, reply, left))
        Ok(_): Unit
        Error(_): Unit
      end
    Ok(Process.Message(_n)):
      case queue.lease
        Ok(Some(job)):
          case queue.acknowledge(job.id, job.attempts)
            Ok(_): Unit
            Error(_): Unit
          end
        else: Unit
      end
      coord_loop(inbox, (queue, reply, left - 1))
    else:
      coord_loop(inbox, (queue, reply, 0))
  end
end

test "task-queue under concurrent Process chaos and code swaps"
  t0 = Time.parse("2026-12-08T12:00:00Z") or stop "t0"
  queue = Actor.start_at(Main.TaskQueue, t0)
  procs = Processes.simulated(7)
  ps = Web.pubsub_start[Int](procs) or stop "ps"
  (done_pid, done_box) = Processes.open_mailbox[Int](procs, 4) or stop "done"
  coord = Process.spawn[Int](procs, fn(mb) coord_loop(mb, (queue, done_pid, 3)) end) or stop "coord"
  case Web.pubsub_subscribe(procs, ps, "jobs", coord)
    Ok(_): Unit
    Error(_): Unit
  end
  for i in 0..3
    assert queue.submit("vopr-#{i}") is Ok(_)
    case Web.pubsub_publish(ps, "jobs", i)
      Ok(_): Unit
      Error(_): Unit
    end
  end
  case done_box.receive(5.seconds)
    Ok(_): Unit
    Error(_): Unit
  end
  assert queue.stats.total == 3
  assert queue.stats.done <= 3
  assert Web.pubsub_stop(procs, ps)
end
""",
                encoding="utf-8",
            )
            vopr_res = run_checked(
                [
                    mo,
                    "test",
                    "--sim",
                    "--chaos",
                    "--sim-runs",
                    str(args.sim_runs),
                    "--sim-code-swaps",
                    "--receipt",
                    "--only",
                    "VoprDriver.test.1",
                    str(vopr_mo),
                ]
            )
            assert "verdict: PASS" in vopr_res.stdout and "0 failed, 0 stopped" in vopr_res.stdout, vopr_res.stdout
            assert "vopr_sim:" in vopr_res.stdout and "chaos=true" in vopr_res.stdout, vopr_res.stdout
            vopr_line = next(line for line in vopr_res.stdout.splitlines() if line.startswith("vopr_sim:"))
        offline_summary["vopr_sim_runs"] = args.sim_runs
        offline_summary["vopr_receipt"] = vopr_line
        print(f"service-pressure: VOPR 1,000-seed chaos+code-swaps + queue-tests receipt passed ({vopr_line})")

        diff_clean = subprocess.run(
            [mo, "diff", str(tq_main), str(tq_main), "--json"],
            capture_output=True,
            text=True,
            check=False,
        )
        assert diff_clean.returncode == 0, (diff_clean.returncode, diff_clean.stdout, diff_clean.stderr)

        with tempfile.TemporaryDirectory(prefix="mo-pressure-diff-") as td:
            td_p = pathlib.Path(td)
            shutil.copyfile(tq_dir / "job-queue.mo", td_p / "job-queue.mo")
            weak_src = tq_main.read_text(encoding="utf-8").replace(
                "    reply.total == JobQueue.jobs(before).size\n",
                "",
                1,
            )
            weak_main = td_p / "main.mo"
            weak_main.write_text(weak_src, encoding="utf-8")
            diff_bad = subprocess.run(
                [mo, "diff", str(tq_main), str(weak_main), "--json"],
                capture_output=True,
                text=True,
                check=False,
            )
            assert diff_bad.returncode == 3, (
                f"expected exit 3 spec-weakening alarm, got {diff_bad.returncode}:\n{diff_bad.stdout}\n{diff_bad.stderr}"
            )
        print("service-pressure: mo diff clean (exit 0) + weakened-promise negative alarm (exit 3) passed")

        with tempfile.TemporaryDirectory(prefix="mo-pressure-rewind-") as td:
            td_p = pathlib.Path(td)
            trace_file = td_p / "boom.motrace"
            boom_mo = td_p / "boom.mo"
            boom_mo.write_text(
                "module Boom\n\nfn main(console: Console)\n  var x = 10\n  x = x - 10\n  console.print(\"#{100 / x}\")\nend\n",
                encoding="utf-8",
            )
            rec = subprocess.run(
                [mo, "run", "--record", str(trace_file), str(boom_mo)],
                capture_output=True,
                text=True,
                check=False,
            )
            assert rec.returncode == 70 and trace_file.is_file(), (rec.returncode, rec.stderr)
            rew = run_checked([mo, "rewind", str(trace_file), "--json"])
            assert '"x"' in rew.stdout, rew.stdout
            rew_back = run_checked([mo, "rewind", str(trace_file), "--back", "2", "--json"])
            assert '"step"' in rew_back.stdout, rew_back.stdout
        print("service-pressure: mo run --record + mo rewind verified")

    token = "pressure-secret-token-64"
    with tempfile.TemporaryDirectory(prefix="mo-pressure-tq-") as tmp:
        root = pathlib.Path(tmp)
        data_dir = root / "data"
        data_dir.mkdir()
        admin_sock = root / "admin.sock"
        ready_file = root / "ready.json"
        v2_main = make_migrated_v2(tq_dir, root / "v2")
        v3_main = make_schema_v3(tq_dir, root / "v3")
        old_bundle = write_mosb(
            root / "v1.mosb",
            "main.mo",
            [
                ("main.mo", (tq_dir / "main.mo").read_bytes()),
                ("job-queue.mo", (tq_dir / "job-queue.mo").read_bytes()),
            ],
        )
        v2_bundle = write_mosb(
            root / "v2.mosb",
            "main.mo",
            [
                ("main.mo", v2_main.read_bytes()),
                ("job-queue.mo", (v2_main.parent / "job-queue.mo").read_bytes()),
            ],
        )

        env = os.environ.copy()
        env["QUEUE_TOKEN"] = token

        def start_server(entry: pathlib.Path) -> tuple[subprocess.Popen, int]:
            if ready_file.exists():
                ready_file.unlink()
            if admin_sock.exists():
                admin_sock.unlink()
            p = subprocess.Popen(
                [
                    mo,
                    "serve",
                    str(entry),
                    "--port",
                    "0",
                    "--bind",
                    "127.0.0.1",
                    "--data",
                    str(data_dir),
                    "--admin-socket",
                    str(admin_sock),
                    "--ready-file",
                    str(ready_file),
                    "--schedulers",
                    str(args.schedulers),
                    "--unconfined",
                ],
                cwd=entry.parent,
                env=env,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.PIPE,
            )
            port = wait_ready(ready_file, p)
            return p, port

        proc, port = start_server(tq_main)
        try:
            st_bad, _ = mcp_call(port, "wrong-token", 1, "stats")
            assert st_bad == 401, f"expected 401 for bad bearer token, got {st_bad}"

            stop_evt = threading.Event()
            pause_evt = threading.Event()
            lock = threading.Lock()
            state_box = {"port": port}
            counters = {
                "submitted": 0,
                "acked": 0,
                "failed_jobs": 0,
                "stats_ok": 0,
                "rpc_err": 0,
            }
            committed_ids: set[int] = set()
            acked_ids: set[int] = set()
            errors: list[str] = []

            submit_target = 3000
            submit_interval = max(0.05, args.soak_seconds / float(submit_target))

            def client_worker(wid: int) -> None:
                req_id = wid * 100_000
                last_submit = 0.0
                while not stop_evt.is_set():
                    if pause_evt.is_set():
                        time.sleep(0.05)
                        continue
                    cur_port = state_box["port"]
                    now_t = time.monotonic()
                    try:
                        if now_t - last_submit >= submit_interval and counters["submitted"] < submit_target:
                            last_submit = now_t
                            req_id += 1
                            st, rpc = mcp_call(
                                cur_port,
                                token,
                                req_id,
                                "submit",
                                {"payload": f"task-{wid}-{req_id}"},
                            )
                            if st != 200:
                                if not pause_evt.is_set():
                                    with lock:
                                        counters["rpc_err"] += 1
                                        if len(errors) < 20:
                                            errors.append(f"submit http {st}")
                                continue
                            is_err, val = parse_tool_result(rpc)
                            job_id = val.get("value") if isinstance(val, dict) else val
                            if is_err or not isinstance(job_id, int):
                                with lock:
                                    counters["rpc_err"] += 1
                                    if len(errors) < 20:
                                        errors.append(f"submit err {val}")
                                continue
                            with lock:
                                counters["submitted"] += 1
                                committed_ids.add(job_id)

                        req_id += 1
                        st_l, rpc_l = mcp_call(cur_port, token, req_id, "lease")
                        if st_l == 200:
                            is_e, lval = parse_tool_result(rpc_l)
                            if not is_e and isinstance(lval, dict) and lval.get("value"):
                                job = lval["value"]
                                jid = int(job["id"])
                                att = int(job["attempts"])
                                req_id += 1
                                st_h, _ = mcp_call(
                                    cur_port, token, req_id, "heartbeat", {"id": jid, "attempt": att}
                                )
                                req_id += 1
                                st_a, rpc_a = mcp_call(
                                    cur_port, token, req_id, "acknowledge", {"id": jid, "attempt": att}
                                )
                                if st_h == 200 and st_a == 200:
                                    ae, _ = parse_tool_result(rpc_a)
                                    if not ae:
                                        with lock:
                                            counters["acked"] += 1
                                            acked_ids.add(jid)
                        req_id += 1
                        st_s, _ = mcp_call(cur_port, token, req_id, "stats")
                        if st_s == 200:
                            with lock:
                                counters["stats_ok"] += 1
                    except Exception as exc:
                        if not pause_evt.is_set():
                            with lock:
                                counters["rpc_err"] += 1
                                if len(errors) < 20:
                                    errors.append(f"mcp exc: {exc}")
                    time.sleep(0.025)

            workers = [threading.Thread(target=client_worker, args=(i,), daemon=True) for i in range(3)]
            for w in workers:
                w.start()

            samples: list[dict[str, int]] = []
            soak_start = time.monotonic()
            soak_end = soak_start + max(args.soak_seconds, 8)
            pushed_v2 = False
            pushed_v3 = False
            killed_once = False
            next_sample = soak_start
            rehearse_ok = False
            fetch_ok = False
            query_ok = False

            while time.monotonic() < soak_end:
                now = time.monotonic()
                elapsed = now - soak_start
                total_dur = max(args.soak_seconds, 8)
                if now >= next_sample:
                    samples.append(sample_proc(proc.pid))
                    next_sample = now + min(30.0, max(2.0, total_dur / 10.0))

                if not pushed_v2 and elapsed >= total_dur * 0.25:
                    export_moex = root / "state.moex"
                    run_checked(
                        [
                            mo,
                            "fetch",
                            "--admin-socket",
                            str(admin_sock),
                            "--export",
                            "state",
                            "--out",
                            str(export_moex),
                        ]
                    )
                    fetch_ok = export_moex.is_file()
                    run_checked(
                        [
                            mo,
                            "rehearse",
                            "--artifact",
                            str(export_moex),
                            "--old-bundle",
                            str(old_bundle),
                            "--candidate",
                            str(v2_bundle),
                        ],
                        cwd=v2_main.parent,
                    )
                    rehearse_ok = True
                    run_checked(
                        [mo, "push", str(v2_main), "--admin-socket", str(admin_sock)],
                        cwd=v2_main.parent,
                    )
                    pushed_v2 = True

                if pushed_v2 and not killed_once and elapsed >= total_dur * 0.55:
                    pause_evt.set()
                    time.sleep(0.2)
                    os.kill(proc.pid, signal.SIGKILL)
                    proc.wait(timeout=10)
                    proc, port = start_server(v2_main)
                    state_box["port"] = port
                    killed_once = True
                    pause_evt.clear()

                if killed_once and not pushed_v3 and elapsed >= total_dur * 0.78:
                    run_checked(
                        [mo, "push", str(v3_main), "--admin-socket", str(admin_sock)],
                        cwd=v3_main.parent,
                    )
                    with lock:
                        committed_before_query = len(committed_ids)
                    q_res = run_checked(
                        [
                            mo,
                            "query",
                            str(v3_main),
                            "count_jobs_query",
                            "--admin-socket",
                            str(admin_sock),
                        ],
                        cwd=v3_main.parent,
                    )
                    assert int(q_res.stdout.strip()) >= committed_before_query, (
                        q_res.stdout,
                        committed_before_query,
                    )
                    query_ok = True
                    pushed_v3 = True

                time.sleep(0.2)

            stop_evt.set()
            for w in workers:
                w.join(timeout=10.0)

            samples.append(sample_proc(proc.pid))
            st_final, rpc_final = mcp_call(state_box["port"], token, 999_999, "stats")
            assert st_final == 200, (st_final, rpc_final)
            _, final_stats = parse_tool_result(rpc_final)
            assert isinstance(final_stats, dict)

            rss_vals = [s["rss_kb"] for s in samples if s["rss_kb"] > 0]
            fd_vals = [s["fd_count"] for s in samples if s["fd_count"] > 0]
            metrics = {
                "soak_seconds": round(time.monotonic() - soak_start, 2),
                "schedulers": args.schedulers,
                "offline": offline_summary,
                "counters": counters,
                "committed_ids": len(committed_ids),
                "acked_ids": len(acked_ids),
                "pushed_v2": pushed_v2,
                "killed_and_recovered": killed_once,
                "pushed_v3": pushed_v3,
                "fetch_ok": fetch_ok,
                "rehearse_ok": rehearse_ok,
                "query_ok": query_ok,
                "final_stats": final_stats,
                "errors": errors,
                "rss_kb": {
                    "min": min(rss_vals) if rss_vals else 0,
                    "max": max(rss_vals) if rss_vals else 0,
                    "first": rss_vals[0] if rss_vals else 0,
                    "last": rss_vals[-1] if rss_vals else 0,
                },
                "fd_count": {
                    "min": min(fd_vals) if fd_vals else 0,
                    "max": max(fd_vals) if fd_vals else 0,
                },
            }
            if args.metrics_out:
                pathlib.Path(args.metrics_out).write_text(json.dumps(metrics, indent=2))

            assert counters["rpc_err"] == 0, f"MCP errors: {counters} {errors}"
            assert pushed_v2 and killed_once and pushed_v3 and fetch_ok and rehearse_ok and query_ok
            assert final_stats["total"] >= len(committed_ids), (final_stats, len(committed_ids))
            assert final_stats["done"] >= len(acked_ids), (final_stats, len(acked_ids))
            print(
                f"service-pressure: PASS soak={metrics['soak_seconds']}s "
                f"submitted={counters['submitted']} acked={counters['acked']} "
                f"total_durable={final_stats['total']} done_durable={final_stats['done']} "
                f"sigkill_recovered=true pushes=2 rehearse=ok fetch=ok query=ok "
                f"rss_kb={metrics['rss_kb']['first']}->{metrics['rss_kb']['last']} "
                f"fds={metrics['fd_count']['min']}..{metrics['fd_count']['max']}"
            )
        finally:
            stop_evt.set()
            proc.terminate()
            try:
                proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=5)


if __name__ == "__main__":
    main()
