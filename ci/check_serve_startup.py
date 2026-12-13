#!/usr/bin/env python3
"""Measure Arvo startup and folder-only recovery through a verified HTTPS response."""

import argparse
import json
import statistics
import subprocess
import tempfile
import time
from contextlib import contextmanager
from pathlib import Path

from check_pressure_arvo import build_arvo_main, generate_self_signed_tls, https_request, sample_proc


MAX_WARM_GROWTH_KIB = 32 * 1024
ROUTES = ("Account", "Billing", "Catalog", "Export", "Inbox", "Profile", "Search", "Settings", "Team")


def application(app, version):
    imports = []
    routes = []
    for name in ROUTES:
        path = name.lower()
        (app / f"{path}.mo").write_text(f'''module {name}
expose page
use HttpServer

fn page() : HttpServer.Response
  HttpServer.text(200, "{name} {version}")
end
''')
        imports.append(f"use {name}\n")
        routes.append(f'.get("/{path}", fn(_ctx, _req) {name}.page() end)')
    source = build_arvo_main(version).replace("use Audit", "".join(imports) + "use Audit")
    source = source.replace("Web.new[Ctx]()", "Web.new[Ctx]()" + "".join(routes), 1)
    (app / "main.mo").write_text(source)


def health(port, generation, previous_hits, *, pushing=False):
    deadline = time.monotonic() + 10
    hits = previous_hits
    while time.monotonic() < deadline:
        status, _, body = https_request(port, "GET", "/health")
        hits += 1
        payload = json.loads(body)
        assert status == 200 and payload["hits"] == hits, (status, payload)
        if payload["version"] == f"v{generation}":
            return hits
        assert pushing and payload["version"] == f"v{generation - 1}", payload
        time.sleep(0.05)
    raise TimeoutError(f"generation {generation} did not answer")


def ready(server, path):
    deadline = time.monotonic() + 60
    while time.monotonic() < deadline:
        if server.poll() is not None:
            raise RuntimeError(f"serve exited with {server.returncode}")
        if path.exists():
            return json.loads(path.read_text())["port"]
        time.sleep(0.001)
    raise TimeoutError("server did not publish its port")


@contextmanager
def serving(command, cwd):
    with subprocess.Popen(command, cwd=cwd, stdout=subprocess.DEVNULL) as server:
        try:
            yield server
        finally:
            if server.poll() is None:
                server.terminate()
                try:
                    server.wait(timeout=15)
                except subprocess.TimeoutExpired:
                    server.kill()
                    raise


def measure(mo, engine, pushes):
    with tempfile.TemporaryDirectory(prefix="mo-start-") as folder:
        root = Path(folder)
        app, data = root / "app", root / "data"
        data.mkdir()
        generate_self_signed_tls(data)
        subprocess.run([mo, "kit", "add", "arvo-auth", "arvo-web", "worker-pool", "--dir", app],
                       check=True, stdout=subprocess.DEVNULL)
        application(app, "v1")
        entry = app / "main.mo"
        index = json.loads(subprocess.check_output([mo, "check", "--emit=symbols", "--json", entry]))
        modules = sum(not m["library"] for m in index["modules"])
        assert modules >= 20, modules
        port_file, admin = root / "ready.json", root / "admin.sock"
        command = [mo, "serve", "--data", data, "--engine", engine, "--port", "0",
                   "--bind", "127.0.0.1", "--schedulers", "4", "--ready-file", port_file,
                   "--admin-socket", admin]
        start = time.perf_counter()
        with serving([*command, entry], app) as server:
            port = ready(server, port_file)
            ready_ms = round(1000 * (time.perf_counter() - start), 1)
            hits = health(port, 1, 0)
            response_ms = round(1000 * (time.perf_counter() - start), 1)
            rss = [sample_proc(server.pid)["rss_kb"]]
            for i in range(2, pushes + 2):
                application(app, f"v{i}")
                subprocess.run([mo, "push", entry, "--admin-socket", admin], cwd=app,
                               check=True, stdout=subprocess.DEVNULL, timeout=90)
                hits = health(port, i, hits, pushing=True)
                rss.append(sample_proc(server.pid)["rss_kb"])
            server.kill()
            server.wait(timeout=15)

        port_file.unlink(missing_ok=True)
        start = time.perf_counter()
        with serving(command, root) as server:
            port = ready(server, port_file)
            restart_ready_ms = round(1000 * (time.perf_counter() - start), 1)
            health(port, pushes + 1, hits)
            restart_response_ms = round(1000 * (time.perf_counter() - start), 1)
        result = dict(modules=modules, ready_ms=ready_ms, response_ms=response_ms, rss_kib=rss,
                      restart_ready_ms=restart_ready_ms, restart_response_ms=restart_response_ms)
        if pushes >= 8:
            if not all(rss):
                raise RuntimeError("RSS measurement requires Linux /proc")
            warm = rss[pushes // 2:]
            result["warm_growth_kib"] = max(warm) - warm[0]
        return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mo", type=Path)
    parser.add_argument("--baseline", type=Path, help="compare to another JIT binary instead of VM")
    parser.add_argument("--pairs", type=int, default=5)
    parser.add_argument("--pushes", type=int, default=0)
    parser.add_argument("--check", action="store_true",
                        help="require JIT median readiness <1s and <32 MiB growth over the last half of 8+ pushes")
    args = parser.parse_args()
    if args.pairs < 1 or args.pushes < 0:
        parser.error("pairs must be positive and pushes nonnegative")
    mo = args.mo.resolve()
    reference = ("baseline", args.baseline.resolve(), "jit") if args.baseline else ("vm", mo, "vm")
    variants = [reference, ("jit", mo, "jit")]
    timings = {name: [] for name, _, _ in variants}
    growth = []
    for trial in range(args.pairs):
        for name, binary, engine in variants:
            sample = measure(binary, engine, args.pushes)
            print(json.dumps(dict(trial=trial, name=name, **sample)), flush=True)
            timings[name].append(sample)
            if name == "jit" and "warm_growth_kib" in sample:
                growth.append(sample["warm_growth_kib"])
        variants.reverse()
    for name, samples in timings.items():
        print(json.dumps(dict(name=name, **{
            f"median_{key}": statistics.median(s[key] for s in samples)
            for key in ("ready_ms", "response_ms", "restart_ready_ms", "restart_response_ms")
        })))
    if args.check and statistics.median(s["ready_ms"] for s in timings["jit"]) >= 1000:
        raise SystemExit("JIT median readiness reached one second")
    if args.check and max(growth, default=0) >= MAX_WARM_GROWTH_KIB:
        raise SystemExit("JIT warm RSS growth reached 32 MiB")


if __name__ == "__main__":
    main()
