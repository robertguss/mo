# Mo Master Roadmap

Single authoritative execution map for Mo, governed by [CONSTITUTION.md](CONSTITUTION.md) and
enforced by [AGENTS.md](../AGENTS.md). Supersedes all prior roadmaps.

**Operating rules for every session and agent:**
1. Work strictly in order. Do not start a later phase before the active milestone's exit gate passes.
2. Any milestone marked `[GATE]` requires an approved plain-English design memo from Robert before
   writing code.
3. The code is always the source of truth. Update checkboxes here as each slice lands; keep prose
   minimal and delete stale docs and code comments rather than letting them rot.

---

## Current Position

- **Completed Phase:** Phase 7 — External Dogfood Hardening & Pre-1.0 Polish
- **Last Completed Milestone:** `7.4` Cold-Start JIT, Pure-Mo `Url` Perf & Runtime Paydown
- **Next Required Action:** Track the deployed `mo-links` archive checks through sustained use, restarts and live upgrades on `0.9.5`. Use a stopped copy to check replay before changing the runtime. Defer any `1.0` evaluation until sustained real-world stability.

| Phase | Focus | Progress | Status |
| --- | --- | --- | --- |
| **Phase 1** | Clean House (subtract dead weight, stale docs & comments) | 4 / 4 | Done |
| **Phase 2** | BEAM Process Runtime & VOPR Simulator | 3 / 3 | Done |
| **Phase 3** | Thin `HttpServer` Brick & Pure-Mo Web / Arvo | 3 / 3 | Done |
| **Phase 4** | Stdlib Audit, `*_raw` Elimination & Zero-Trust Supply Chain | 2 / 2 | Done |
| **Phase 5** | Deterministic Verification Suite (`pstack` in Mo) | 4 / 4 | Done |
| **Phase 6** | Performance, Hot Code Swap, Cranelift & Pressure Testing | 4 / 4 | Done |
| **Phase 7** | External Dogfood Hardening & Pre-1.0 Polish | 4 / 4 | Done |

---

## Phase 1 — Clean House

Remove dead weight, vestigial syntax, misleading docs, and comment clutter before building new
foundations.

- [x] **1.1 Evict Desktop GUI (`Display` / `crates/mo-gui`) `[GATE]`**
  - **Delete:** `crates/mo-gui`, `lib/display.mo`, all 17 `DISPLAY_*` hostops in
    `crates/mo-def/defs/hostops.def`, `Display` capability/types across `mo-check`/`mo-host`/`mo-bytecode`/`mo-vm`,
    `mo install --app`, `--inspect-socket`, `experimental-gui` Cargo feature and GUI deps
    (`winit`, `softbuffer`, `arboard`, `tiny-skia`, `cosmic-text`), `examples/desktop-counter.mo`,
    and all `Display` entries in `docs/reference/README.md`, `docs/design/library.md`,
    `docs/agent-guide.md`, `docs/design/sandbox-properties.md`, and `docs/design/architecture.md`.
  - **Keep:** Binary `Files.File` handles and endian `Bytes` primitives.
  - **Exit Gate:** `rg -i "mo-gui|mo_gui|DISPLAY_|experimental-gui|desktop-counter" crates/ lib/ Cargo.toml`
    returns 0 GUI matches after excluding terminal width and diagnostic formatting;
    `sh ci/library_map.sh` and the `rust`, `drivers`, and `static` checks pass.

- [x] **1.2 Remove Vestigial `Simulation` and `service` Remnants `[GATE]`**
  - **Delete:** Obsolete `Simulation` entries in `CAPABILITY_NAMES` and `BUILTIN_TYPES`
    (`crates/mo-check/src/types.rs`) and any dead `service ... end` remnants not required by
    `durable actor`.
  - **Exit Gate:** `make -C grammar grammar` and `bash ci/check.sh rust drivers` pass.

- [x] **1.3 Prune Archived Experiments, Stale Docs, and Code Comments**
  - **Change:** Decouple `ci/check.sh`, `ci/check_offline.py`, and `ci/cli_promises.py` from
    the archived experiments (moving the active regression fixtures into `ci/` and `tests/`), sync
    remaining active specs (`docs/design/architecture.md`, `docs/design/saved-state.md`,
    `docs/reference/README.md` `mo build` wording), strip inline code comments across `crates/` and
    `lib/`, and add a CI check blocking new inline comments.
  - **Delete:** The archived experiments and the pre-cleanup `v0.9.5` feature audit.
  - **Exit Gate:** `mo run tools/linkcheck.mo`, `bash ci/check.sh rust drivers static`, and comment
    hygiene check pass.

- [x] **1.4 Test Suite Audit & Coverage Baseline**
  - **Change:** Measure workspace Rust test coverage, audit existing tests to delete redundant or
    implementation-coupled tests, and establish a `>= 85%` coverage baseline.
  - **Exit Gate:** Reproducible coverage measurement `>= 85%`; `bash ci/check.sh rust` passes.

---

## Phase 2 — BEAM Process Runtime & VOPR Simulator

Build Mo's core two-role concurrency architecture (`process` alongside `durable actor`) with fault
isolation, capability confinement, and deterministic simulation.

- [x] **2.1 Process Surface & Capability Confinement `[GATE]`**
  - **Build:** `process` syntax and types (`Process`, `Pid`, `Mailbox`, `MonitorRef`), dynamic
    `spawn` accepting only explicitly passed/attenuated capabilities, mandatory bounded mailbox
    limits in `crates/mo-def/defs/limits.h`, mandatory deadlines on blocking receive/call, Bison
    LR(1) grammar updates, and Lean Core updates.
  - **Exit Gate:** `make -C grammar grammar`, `bash ci/check.sh rust lean`, and negative checker
    tests proving ungranted capabilities cannot cross `spawn`.

- [x] **2.2 Isolated-Heap Preemptive VM Scheduler, Links, Monitors & Supervisors `[GATE]`**
  - **Build:** Per-process isolated heaps with deep-copy/immutable-share messaging (zero shared
    mutable state), reduction-budget preemptive scheduler in `crates/mo-vm`, direct-style I/O inside
    processes (zero `async`/`await` coloring), links, monitors, trap-exits, and OTP-style
    supervisors (`one_for_one`, `one_for_all`, `rest_for_one`, restart budgets) in
    `lib/supervisor.mo`.
  - **Delete:** `Task`'s VM magic-string hook in `crates/mo-vm/src/task.rs`; reimplement
    `lib/task.mo` (`Task.all`, `Task.race`, `Task.map_bounded`) in pure Mo on `process`.
  - **Exit Gate:** Fault-isolation tests proving crashing/OOM processes never corrupt siblings;
    supervisor restart-intensity tests; `rg "task\.mo" crates/mo-vm/` returns 0 matches.

- [x] **2.3 Deterministic Seeded Scheduler & Mo VOPR (`mo test --sim` / `--chaos`)**
  - **Build:** Single-seed deterministic scheduler in `crates/mo-vm` and `crates/mo-test` driving
    processes and fake capabilities, injecting crashes at message boundaries, duplicate deliveries
    (idempotency checks), out-of-order messages, and timer storms, shrinking failures to minimal
    reproducible traces (`--seed`). Sync `models/` TLA+ specs with the scheduler and durable-actor
    upgrade protocol and add a Rust-level VOPR scheduler simulator.
  - **Exit Gate:** Identical `--seed` produces byte-identical traces; VOPR catches planted
    race/idempotency defects and shrinks them; TLC passes on `models/`.

---

## Phase 3 — Thin `HttpServer` Brick & Pure-Mo Web / Arvo

Move web routing, OpenAPI, hubs, jobs, and Arvo out of the Rust compiler and into pure Mo on top of
Phase 2 processes.

- [x] **3.1 Thin Capability-Confined `HttpServer` Transport Brick `[GATE]`**
  - **Build:** `HttpServer` capability in `crates/mo-def/defs/hostops.def`, `crates/mo-host`, and
    `lib/http-server.mo`: HTTP/1.1, TLS (`rustls`), streaming bodies, RFC 6455 WebSocket framing,
    SSE framing, named pool/timeout limits in `limits.h`, and a zero-socket in-memory
    `HttpServer.fake()` for `mo test`.
  - **Exit Gate:** Transport + `HttpServer.fake()` tests, `sh ci/library_map.sh`, and
    `bash ci/check.sh rust drivers` pass.

- [x] **3.2 `Json.schema[T]()` & Pure-Mo Web / OpenAPI / Jobs / MCP Core `[GATE]`**
  - **Build:** Compiler-derived `Json.schema[T]()` (JSON Schema / OpenAPI 3.1 from Mo structs and
    enums), pure-Mo router, middleware, exhaustive `case` error-to-status mapping, process-backed
    WebSocket/SSE hubs, background job workers, and MCP-over-HTTP handlers.
  - **Exit Gate:** Pure-Mo web app serves HTTP, WebSockets, SSE, OpenAPI 3.1 `/docs`, jobs, and MCP
    tools, verified via zero-socket `mo test` and live loopback tests.

- [x] **3.3 Delete `api ... end` Compiler DSL & Rust `mo-service` Web Sprawl `[GATE]`**
  - **Delete:** `api ... end` syntax/checker/lowering (`crates/mo-check/src/apis.rs`,
    `crates/mo-lower/src/apis.rs`), hardcoded Rust HTTP/WS/SSE/job code in `crates/mo-service`
    (`api_server.rs`, `ws_hub`, `sse_broker`, `sse_relay`, `SpawnJob`), `lib/api.mo`, and `ApiTest`.
    Scope `crates/mo-service` strictly to durable-actor storage, `--admin-socket`, and live upgrade
    support.
  - **Migrate:** Port `packages/arvo/`, `examples/arvo-starter/`, and `services/*` onto
    `HttpServer` and Phase 2 processes in the same wave (no compatibility shims).
  - **Exit Gate:** `apis.rs` removed from `mo-check` and `mo-lower`; all `packages/arvo/`,
    `examples/`, and `services/` pass `mo test`; `bash ci/check.sh rust drivers static` passes.

---

## Phase 4 — Stdlib Audit, `*_raw` Elimination & Zero-Trust Supply Chain

Harden the standard library to Tiger Style standards and build Mo's four-layer supply-chain defense.

- [x] **4.1 Audit All `lib/` Bricks & Eliminate All `*_raw` Seams `[GATE]`**
  - **Change:** Audit every `lib/*.mo` module and replace every remaining `*_raw` primitive and
    hostop with typed `enum` error returns. Add round-trip `promise`s + negative-space fuzzing to
    every codec/parser Brick and reference-model differential tests to every stateful collection
    Brick.
  - **Exit Gate:** `rg "_raw" crates/mo-def/defs/{prims,hostops}.def` returns 0 matches;
    `sh ci/library_map.sh`, `cargo test --workspace`, and `mo test` across all stdlib suites pass.

- [x] **4.2 Owned Kits, Spec Recipes & Capability-Jailed `mo.toml` `[GATE]`**
  - **Build:**
    - Owned Kit scaffolds (`mo kit`) for copy-into-repo app infrastructure (auth, sessions, admin,
      Arvo starters).
    - Spec Recipes (`mo check --recipe`) verifying locally generated implementations against shared
      signatures, capability ceilings, `examples`, `promise`s, and `test`s.
    - Enforced per-dependency `allow = [...]` ceilings in `mo.toml`, compiler, bytecode verifier,
      and `mo diff`.
    - Enforced Layer 0 invariant: zero build-time code execution, zero macros, zero install scripts.
  - **Exit Gate:** Negative tests prove jailed dependencies fail when exceeding `allow = [...]`;
    recipe conformance tests pass; `mo diff` alarms on widened dependency capabilities.

---

## Phase 5 — Deterministic Verification Suite (`pstack` in Mo)

Compile high-signal verification practices into deterministic `mo` compiler and CLI commands.

- [x] **5.1 `mo statechart` on Real Mo Actors `[GATE]`**
  - **Build:** Bounded state-space explorer over compiled Mo `actor` / `durable actor` bytecode
    emitting a plain-English Mermaid statechart, flagging any `promise` violation with its shortest
    real-code counterexample, and exporting regression tests via `--to-test`.
  - **Exit Gate:** Verified on `job-queue`, `task-queue`, and intentionally broken actors with zero
    model-vs-code drift.

- [x] **5.2 `mo diff` Spec-Weakening Alarm & `mo test --receipt`**
  - **Build:** Upgrade `mo diff` to alarm loudly on deleted/relaxed `promise`s, `forbids` anchors,
    `examples`, `test`s, wire/JSON schema breaks, and widened capabilities, and auto-run
    `mo rehearse` on durable state schema changes. Add machine-generated `mo test --receipt`.
  - **Exit Gate:** Integration tests prove every spec-weakening edit triggers a loud `mo diff`
    alarm and `mo test --receipt` reports exact verifiable run counts.

- [x] **5.3 Anti-Lying `mo bench`**
  - **Build:** Release-only `mo bench` enforcing alternating `A/B` runs (`>= 5` per side), median +
    range overlap checks, black-box anti-DCE sink, output-equality and zero-error assertions, and
    deterministic VM instruction / allocation / RC-reuse limiter counters.
  - **Exit Gate:** Tests prove noisy, erroring, or dead-code-eliminated benchmarks fail or report
    inconclusive.

- [x] **5.4 Black-Box Boundary Tests & Diff-Scoped `--mutants`**
  - **Build:** Public-surface tests (`*_test.mo` / `test public`) restricted to `expose`d APIs and
    fake capabilities, plus `mo test --mutants --changed` scoping mutation checks to functions
    modified since `HEAD`.
  - **Exit Gate:** Negative tests confirm black-box tests cannot reach private helpers;
    `--mutants --changed` kills unasserted mutations in seconds.

---

## Phase 6 — Performance, Hot Code Swap, Cranelift & Pressure Testing

Make Mo fast, live-upgradable across processes, and battle-tested before any `1.0` claim.

- [x] **6.1 VM & Collection Hot-Path Optimization + Zero-`unsafe` Multi-Core Scheduler**
  - **Build:** Optimize VM dispatch (`fast_exec` direct-indexed loop, superinstruction fusions, leaf-op fast paths) and persistent `List` / `Map` / `Set` / `Text` Perceus unique-owner hot paths, plus add a zero-`unsafe` thread-per-core work-stealing multi-core `Scheduler` (`--schedulers N`, `MO_LIMIT_SCHEDULER_WORKERS_MAX = 64`) keeping VOPR `--sim` single-threaded and deterministic.
  - **Exit Gate:** Alternating `mo bench` + `bench/performance/compare_baselines.py` prove Mo beats Python 3 with non-overlapping ranges across all 4 workloads (`cold-start` 0.48x, `text-processing` 0.63x, `map-updates` 0.67x, `list-building` 0.82x), `--schedulers 1` vs `8` scales 5.74x with zero `unsafe`, and 1,000-seed Lean Core differential check passes.

- [x] **6.2 Two-Version Bytecode Hot Code Swap for `process`es `[GATE]`**
  - **Build:** Two-version `CodeServer` (`current` + `old`) across single-core and multi-core schedulers, capability-safe `Process.swap` / `Process.code_upgraded?` / `Process.SwapError` / `Process.CodeSwap` / `Process.CodePurged`, cross-generation wire schemas (`mo-heap::saved`), zero-drop `HttpListenerPool` handoff, non-blocking `mo push` drain + `--force-purge` (`MO_LIMIT_UPGRADE_DRAIN_MS`), and VOPR `--sim-code-swaps` fault injection/shrinking.
  - **Exit Gate:** Single+multi-core `Process.swap` + all 4 `SwapError` tests, 1,000-seed VOPR `--sim-code-swaps` determinism + minimal shrink tests, and live `mo serve` + 3-push `HttpServer` + `Web.PubSub` + `durable actor` zero-drop soak & `--force-purge` tests pass alongside `drivers`, `static`, and `lean` gates.

- [x] **6.3 Pure-Rust Cranelift Load-Time JIT Backend `[GATE]`**
  - **Build:** `BeamAsm`-style pure-Rust Cranelift lowering from verified `MOBC` bytecode in isolated `crates/mo-jit` (quarantining `unsafe` to a 45-line `trampoline.rs` while all 17 other crates stay `#![forbid(unsafe_code)]`), keeping the bytecode VM as canonical oracle and preserving Perceus RC/reuse, exact instruction budgets, deterministic scheduling, two-version hot code swap, and rewind semantics.
  - **Exit Gate:** 1,000-seed VM-vs-Cranelift differential suite passes with 0 divergences (`0/1000` Core seeds, `0/1` fixture, `0/187` runnable goldens), `bench/performance/check_jit.py` passes all 4 compute benchmarks (`>= 2×` non-overlapping: Fibonacci 27.49×, Float kernel 55.83×, Prime sieve 2.39×, State machine 2.92×) plus all 4 regression workloads (`list-building`, `map-updates`, `text-processing`, `cold-start < Python`), and `jit` is now the default production engine on `x86_64`/`aarch64`.

- [x] **6.4 Real-World Pressure Testing & `1.0` Evaluation `[GATE]`**
  - **Verify:** Build and run real applications across all three target domains (full-stack Arvo
    web app `ci/check_pressure_arvo.py`, daily-driver CLI `tools/mopack/`, long-running living
    stateful service `ci/check_pressure_service.py`), run 30-minute dedicated `exe.dev` soaks for
    both Arvo (`101,920` HTTP, `16,703` SSE, `16,703` WS, `33,972` jobs, `6` live pushes, `0`
    errors) and Task-Queue (`3,000` durable jobs, `81,193` stats RPCs, `SIGKILL` WAL recovery,
    two live upgrades, `1,000`-seed VOPR chaos, `0` errors), run 4-axis cross-model `interrogate`
    audits (fixing 18 confirmed P1/P2 audit findings + 4 Stage-5 production bugs including the
    cross-generation durable-actor `MutatingReply` live-upgrade fix), hold `>= 85%` workspace line
    coverage (`85.03%` lines / `86.65%` functions), and pass `CI=1 bash ci/check.sh` across all 6
    groups (`rust`, `static`, `drivers`, `bench`, `lean`, `models`) plus 1,000-seed JIT differential
    and `bench/performance/check_jit.py`.
  - **Outcome:** All Stage 1–5 technical gates passed and merged (`#484`). External dogfooding
    (`mo-links`, 21 modules deployed and live-upgraded on `exe.dev`) surfaced 14 concrete pre-1.0
    findings (`DF-001`–`DF-014`); Robert explicitly deferred `1.0` (`version.def` remains `0.9.5`)
    and opened Phase 7 to harden Mo against real external usage.

---

## Phase 7 — External Dogfood Hardening & Pre-1.0 Polish

Resolve the real-world runtime, security, prelude, DX, and performance gaps exposed by external
dogfooding (`mo-links`, `DF-001`–`DF-014`) and Phase 6.4 audits before revisiting any `1.0`
readiness evaluation. Each milestone gets its own deep-dive implementation plan before execution.

- [x] **7.1 Live-Upgrade & Capability Root Correctness `[GATE]`**
  - **Fix (`DF-014`):** Make `Process.code_upgraded?` distinguish real cross-generation upgrades
    from single-generation VOPR `--sim-code-swaps`, harden `Web.PubSub` (`pubsub_start`) swap-error
    cleanup, and make `Web.JobPool` (`job_pool_start`), `Supervisor` (`lib/web.mo`,
    `lib/supervisor.mo`), and `kits/worker-pool` gracefully drain and exit on `Process.CodeSwap`
    so consecutive `mo push` calls never stall with `E1415: old generation still pinned`.
  - **Fix (`DF-009`):** Unify capability root directories under `mo serve --data DIR` so `Files`,
    `ReadFiles`, `Command`, and `Sqlite` share a single consistent root (matching `mo serve --help`)
    while protecting reserved durable-actor stores (`service.sqlite*`, `actors.sqlite*`, `actors/`)
    across single-core, multi-core workers, and `Command.allow_read_path`.
  - **Fix (`DF-002`):** Create newly opened SQLite databases atomically with mode `0o600` (with
    SQLite propagating `0o600` onto `-wal`/`-shm` sidecars while preserving existing DB file
    permissions) so apps never widen authority to `Command` (`chmod 600`) or suffer a TOCTOU window.
  - **Exit Gate:** Two consecutive live `mo push` upgrades succeed with zero `--force-purge` over
    `HttpServer` + `Web.PubSub` + `Web.JobPool` + `Supervisor`; integration test proves `mo serve
    --data DIR` aligns `Sqlite`, `Files`, `ReadFiles`, and `Command` roots; `Sqlite.open` DB +
    WAL/SHM sidecars are born `0600` atomically; `sh ci/library_map.sh` and `bash ci/check.sh rust
    drivers static` pass.

- [x] **7.2 Prelude Hygiene, Type Ergonomics & Single-Step Migrations `[GATE]`**
  - **Fix (`DF-003`):** Remove unqualified `EntryKind` (`Link`, `File`, `Folder`, `Other`) and
    `FileError` (`NotFound`, `Failed`, ...) variants from the global prelude, qualifying them
    behind their type/module prefixes (matching `Network.*` and `Sqlite.*`) and migrating in-repo
    callers in the same wave.
  - **Fix (`DF-005`):** Default unconstrained diverging `if`/`case` statements (e.g., both branches
    `return`) to `Unit` instead of raising spurious `E0054`.
  - **Fix (`DF-012`):** Allow read-only actor `calls` handlers whose return type equals `state`
    (distinguish timers by `every` rather than `E0101` return-type heuristics), and improve
    `mo serve --data DIR` missing-directory diagnostics with a quoted creation command.
  - **Fix (`DF-013`):** Load `--migrate-file FILE --migrate Module.fn` for upgrade checks, diff,
    rehearsal, live push and stopped upgrade. Record the migration and its imports with the
    candidate so ordinary application checks and tests need no `UpgradeOld` declarations.
  - **Exit Gate:** Negative and positive tests prove `struct Link` and `NotFound` compile cleanly in
    user modules, diverging `if`/`else` returns type-check cleanly, read-only actor calls returning
    state work, and a single-step `mo push --migrate` keeps the repo `mo check`/`mo test`-clean;
    `make -C grammar grammar` and `bash ci/check.sh rust drivers static lean` pass.

- [x] **7.3 External Project DX, CLI, Docs & Testing Polish**
  - [x] **Projects (`DF-001`, `DF-006`)** — Support `[package]` minimum `mo` and `entry` for
    zero-argument checks and tests, read-only `mo format --check`, and multi-kit installs
    with dependency notes only for missing kits.
  - [x] **Documentation (`DF-007`, `DF-011`)** — List all module members, name built-in
    parameters, correct `mo doc --help` and `Actor.restart`, and generate the reserved module
    list in Reference §10.3 with `python3 ci/check_conformance.py --reserved-modules`.
  - [x] **Web (`DF-011`)** — `Web.job_pool_stop` attempts all three steps and returns `true`
    only when both shutdown sends succeed and the queue acknowledges shutdown.
  - [x] **Testing (`DF-004`, `DF-008`)** — Count expired promise trials as stopped, match
    `--only` substrings and suggest check names, and retire the C-era host driver. Keep
    fakes inside tests and pass them to fixture functions. This preserves `E0098` without
    introducing `test fn` syntax.
  - **Exit Gate:** CLI golden/integration tests cover every updated subcommand and diagnostic;
    `bash ci/check.sh rust drivers static` passes.

- [x] **7.4 Cold-Start JIT, Pure-Mo `Url` Perf & Runtime Paydown**
  - [x] **Cold start (`DF-010`)** — Share the verified image with the matching fresh actor,
    prepare the protocol concurrently, and serve in the VM while the initial JIT compiles.
    Five alternating runs on 21 app modules measured 2,658 ms median readiness at `98b36605`
    and 673 ms with tiered startup. The median first verified HTTPS response took 687 ms.
  - [x] **URL handling (`DF-004`)** — Validate components on bytes, encode with `BytesBuilder`
    and copy unescaped runs when decoding. The HTTP round-trip promise now generates `Text`
    directly. At 200 trials, five runs measured a median 660 ms for the slowest promise.
  - [x] **Runtime maintenance** — Split scheduler operations, simulation, and protocol dispatch.
    Test native code reclamation after actor and scheduler release. Across pushes 8–16,
    JIT RSS grew by 168 KiB on the fixture, below its 32 MiB regression threshold.
  - **Exit Gate:** Run `python3 ci/check_serve_startup.py target/release/mo --baseline OLD_MO
    --pairs 5 --check` for the sub-second startup target and repeat without `--baseline OLD_MO`
    using `--pairs 1 --pushes 16 --check` for RSS. Run `target/release/mo test --json --calls
    200 lib/url.mo` under the default two-second budget, `python3 ci/check_jit_differential.py
    target/release/mo-fe --count 1000` with zero divergences, and `bash ci/check.sh rust drivers static`.

## External validation after Phase 7

- `mo-links` at `55d8fdb` needs two `assert Web.job_pool_stop(...)` updates and
  `entry = "src/main.mo"` for zero-argument checks. An isolated copy passed 158 checks
  and retained the coordinator counter through six pushes and a folder-only restart per engine.
- [x] **Folder-only recovery** — Reuse the first actor’s compiled code when its stored
  program, compilation context and head image match. Replay stays on the VM. Run
  `python3 ci/check_serve_startup.py target/release/mo --pairs 5 --pushes 2 --check`
  to verify the last version and durable counter after a forced stop on both engines.
- Five alternating pairs on the isolated `mo-links` copy with four schedulers and no
  concurrent pressure drivers reduced median folder-only readiness from 3.47 s at
  `6380d5dc` to 1.09 s on JIT and from 1.90 s to 1.10 s on VM. Median time through the
  first verified write was 1.11 s on JIT and 1.12 s on VM. Fresh startup took 1.18 s
  on JIT and 1.19 s on VM, up from 1.15 s and 1.12 s in the same sample.
- The original task-queue pressure test changed the server version twice without changing
  the state schema. The revised test requires `E1421` without a migration, rehearses and
  pushes a real queue revision, then checks every job after recovery and a subsequent push.
- [x] **Live upgrade with a backlog** — `Supervisor.drain_on_upgrade` keeps the old
  `Web.JobPool` workers alive until the queue exits. With one worker, 32 accepted jobs
  held until the swap and then taking 125 ms each all finished. The third generation
  activated without forced purge. Run `cargo test --release -p mo-cli --test hot_swap_tests
  three_generations_job_pool_and_supervisor`.
- [x] **Populated queue validation** — An isolated `mo-links` copy saved 563 bookmarks on
  JIT and 561 on VM. Two live pushes per engine drained without retries. Two forced stops
  per engine each left 24 pending rows requiring explicit recovery. A separate 205-row
  backlog required two batches of 200 and 5.
- [x] **Application recovery in isolation** — With the recovery patch on `mo-links`
  at `55d8fdb`, VM and JIT each finished 205 pending links after a forced stop and
  folder-only restart. Only the interrupted fetch repeated, after its 75-second lease
  expired. Both engines also recovered an interrupted explicit retry and 25 pending
  links from the previous schema. A kill between the SQLite commit and the coordinator
  call left the HTTP counts correct before and after restart. The counts now reflect
  current untrashed links. The coordinator retains its callback history.
- [x] **Controlled rollout** — The live `mo-links` upgrade preserved every bookmark and
  collection. Both initial archive checks matched SQLite. A systemd timer checks every
  15 minutes. Direct upgrade of a copy failed with `E1429` because the recorded tests
  ignored the new Boolean result of `Web.job_pool_stop`. Recording compatible test
  callers on the old runtime first allowed replay and upgrade without editing the store.
- [x] **Direct upgrade across a library change** — A disposable store reproduced
  `E1429` with one logged mutation. Folder preflight and upgrade replay now skip
  recorded top-level test bodies. Invalid handlers still block replay and failing
  candidate tests still block activation. Run `python3 ci/check_upgrade_fallback.py
  target/release/mo`. The isolated `mo-links` upgrade recovered 25 pending links
  directly from the old runtime on both VM and JIT.
