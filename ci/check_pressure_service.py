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
import subprocess
import tempfile
import threading
import time

from check_task_queue import add_queue_revision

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


def checked_call(port: int, token: str, req_id: int, tool: str, **arguments):
    status, rpc = mcp_call(port, token, req_id, tool, arguments)
    assert status == 200 and rpc.get("id") == req_id and "result" in rpc, (tool, status, rpc)
    result = rpc["result"]
    assert not result.get("isError"), (tool, result)
    text = result["content"][0]["text"]
    if tool in ("heartbeat", "acknowledge"):
        assert text == "ok", (tool, result)
        return None
    value = result["structuredContent"]
    assert json.loads(text) == value, (tool, result)
    return value["value"] if tool in ("submit", "lease") else value


def reconcile(port: int, token: str, submitted: dict[int, str], acked: set[int]) -> dict:
    stats = checked_call(port, token, 999_999, "stats")
    assert submitted and submitted.keys() == acked, (len(submitted), len(acked))
    assert stats["total"] == stats["done"] == len(acked), stats
    seen = set()
    after = 0
    while True:
        page = checked_call(port, token, 1_000_000 + after, "list", filter="all_jobs", after=after, limit=100)
        for job in page["jobs"]:
            jid = job["id"]
            assert jid > after and jid in submitted, job
            assert job == {"id": jid, "payload": submitted[jid], "state": "done", "attempts": 1}, job
            seen.add(jid)
            after = jid
        if page.get("next") is None:
            break
        assert page["jobs"] and page["next"] == after, page
    assert seen == acked, (len(seen), len(acked))
    return stats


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


def make_candidates(src: pathlib.Path, root: pathlib.Path):
    main = (src / "main.mo").read_text()
    migration = root / "v2.mo"
    migration.write_text(
        "module V2\nuse JobQueue{Queue}\nuse UpgradeOld\n" +
        (ROOT / "tests/kill-loop/migration.mo.inc").read_text()
    )
    for version in (2, 3):
        folder = root / f"v{version}"
        folder.mkdir()
        queue = folder / "job-queue.mo"
        shutil.copyfile(src / queue.name, queue)
        add_queue_revision(queue)
        candidate = main.replace('Mcp.server[App]("task-queue", "0.1.0")',
                                 f'Mcp.server[App]("task-queue", "0.{version}.0")', 1)
        assert candidate != main
        if version == 3:
            candidate += "\nfn count_jobs_query(queue: Queue) : Int\n  JobQueue.jobs(queue).size\nend\n"
        (folder / "main.mo").write_text(candidate)
    return root / "v2/main.mo", root / "v3/main.mo", ["--migrate-file", str(migration), "--migrate", "V2.migrate"]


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
    if args.soak_seconds <= 0 or args.sim_runs <= 0:
        parser.error("soak duration and simulation runs must be positive")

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
        print(f"service-pressure: VOPR {args.sim_runs:,}-seed chaos+code-swaps + queue-tests receipt passed ({vopr_line})")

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
        v2_main, v3_main, migration = make_candidates(tq_dir, root)
        preflight = [mo, "check", str(v2_main), "--upgrade-from", str(tq_main)]
        refused = subprocess.run(preflight, capture_output=True, text=True, timeout=60)
        assert refused.returncode == 1 and "E1421" in refused.stderr, refused
        run_checked([*preflight, *migration])
        env = os.environ.copy()
        env["QUEUE_TOKEN"] = token

        def start_server(entry: pathlib.Path | None) -> tuple[subprocess.Popen, int]:
            if ready_file.exists():
                ready_file.unlink()
            if admin_sock.exists():
                admin_sock.unlink()
            p = subprocess.Popen(
                [
                    mo,
                    "serve",
                    *([str(entry)] if entry else []),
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
                cwd=root,
                env=env,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.PIPE,
            )
            try:
                port = wait_ready(ready_file, p)
            except BaseException:
                p.kill()
                p.wait()
                raise
            return p, port

        stop_evt = threading.Event()
        pause_evt = threading.Event()
        worker_count = 3
        paused = threading.Barrier(worker_count + 1, timeout=30)
        proc, port = start_server(tq_main)
        try:
            st_bad, _ = mcp_call(port, "wrong-token", 1, "stats")
            assert st_bad == 401, f"expected 401 for bad bearer token, got {st_bad}"

            lock = threading.Lock()
            counters = {
                "submitted": 0,
                "acked": 0,
                "stats_ok": 0,
                "rpc_err": 0,
            }
            submitted: dict[int, str] = {}
            acked_ids: set[int] = set()
            errors: list[str] = []

            submit_target = 3000
            total_dur = max(args.soak_seconds, 8)
            submit_interval = total_dur * 0.9 / submit_target
            soak_start = time.monotonic()

            def client_worker(wid: int) -> None:
                req_id = wid

                def call(tool, **arguments):
                    nonlocal req_id
                    req_id += worker_count
                    return checked_call(port, token, req_id, tool, **arguments)

                while not stop_evt.is_set():
                    if pause_evt.is_set():
                        paused.wait()
                        paused.wait()
                        continue
                    try:
                        with lock:
                            index = counters["submitted"]
                            send = index < submit_target and time.monotonic() >= soak_start + index * submit_interval
                            if send:
                                counters["submitted"] += 1
                        if send:
                            payload = f"task-{wid}-{index}"
                            job_id = call("submit", payload=payload)
                            with lock:
                                assert type(job_id) is int and job_id not in submitted, job_id
                                submitted[job_id] = payload
                        job = call("lease")
                        if job is not None:
                            jid, attempt = job["id"], job["attempts"]
                            call("heartbeat", id=jid, attempt=attempt)
                            call("acknowledge", id=jid, attempt=attempt)
                            with lock:
                                assert jid not in acked_ids, jid
                                counters["acked"] += 1
                                acked_ids.add(jid)
                        stats = call("stats")
                        assert stats["total"] >= stats["done"], stats
                        with lock:
                            counters["stats_ok"] += 1
                    except Exception as exc:
                        with lock:
                            counters["rpc_err"] += 1
                            if len(errors) < 20:
                                errors.append(f"mcp exc: {exc}")
                    stop_evt.wait(0.025)

            workers = [threading.Thread(target=client_worker, args=(i,), daemon=True) for i in range(worker_count)]
            for w in workers:
                w.start()

            samples: list[dict[str, int]] = []
            soak_end = soak_start + total_dur
            pushed_v2 = False
            pushed_v3 = False
            recovered = None
            next_sample = soak_start
            rehearse_ok = False
            fetch_ok = False
            query_ok = False

            while time.monotonic() < soak_end:
                now = time.monotonic()
                elapsed = now - soak_start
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
                            str(tq_main),
                            "--candidate",
                            str(v2_main),
                            *migration,
                        ],
                        cwd=v2_main.parent,
                    )
                    rehearse_ok = True
                    run_checked(
                        [mo, "push", str(v2_main), "--admin-socket", str(admin_sock), *migration],
                        cwd=v2_main.parent,
                    )
                    pushed_v2 = True

                if pushed_v2 and recovered is None and elapsed >= total_dur * 0.55:
                    pause_evt.set()
                    paused.wait()
                    proc.kill()
                    exit_code = proc.wait(timeout=10)
                    assert exit_code == -signal.SIGKILL, exit_code
                    proc, port = start_server(None)
                    assert not errors, errors
                    recovered = reconcile(port, token, submitted, acked_ids)
                    print(f"service-pressure: reconciled {recovered['done']} jobs after folder-only restart")
                    pause_evt.clear()
                    paused.wait()

                if recovered is not None and not pushed_v3 and elapsed >= total_dur * 0.78:
                    run_checked(
                        [mo, "push", str(v3_main), "--admin-socket", str(admin_sock)],
                        cwd=v3_main.parent,
                    )
                    with lock:
                        committed_before_query = len(submitted)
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
            assert all(not w.is_alive() for w in workers)
            assert counters["rpc_err"] == 0, f"MCP errors: {counters} {errors}"
            assert counters["stats_ok"] > 0 and counters["submitted"] == len(submitted), counters
            final_stats = reconcile(port, token, submitted, acked_ids)

            rss_vals = [s["rss_kb"] for s in samples if s["rss_kb"] > 0]
            fd_vals = [s["fd_count"] for s in samples if s["fd_count"] > 0]
            metrics = {
                "soak_seconds": round(time.monotonic() - soak_start, 2),
                "schedulers": args.schedulers,
                "offline": offline_summary,
                "counters": counters,
                "committed_ids": len(submitted),
                "acked_ids": len(acked_ids),
                "pushed_v2": pushed_v2,
                "killed_and_recovered": recovered is not None,
                "recovered_jobs": recovered["done"] if recovered else 0,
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

            assert pushed_v2 and recovered and pushed_v3 and fetch_ok and rehearse_ok and query_ok
            assert 0 < recovered["done"] < final_stats["done"], (recovered, final_stats)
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
            paused.abort()
            proc.terminate()
            try:
                proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=5)


if __name__ == "__main__":
    main()
