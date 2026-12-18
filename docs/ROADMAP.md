# Mo Master Roadmap

Single live execution map for Mo, governed by [CONSTITUTION.md](CONSTITUTION.md) and enforced by
[AGENTS.md](../AGENTS.md).

**Operating rules:**
1. Work strictly in order. Do not start a later phase before the active phase's exit gate passes.
2. Any item marked `[GATE]` requires an approved plain-English design memo from Robert before
   writing code.
3. Each phase below gets its own deep-dive `/plan` before implementation begins.
4. Code is the source of truth; delete stale docs and code comments rather than letting them rot.
5. `crates/mo-def/defs/version.def` stays pre-1.0 (`0.9.5`). No `1.0` evaluation until Phases 0–4
   pass and external services survive sustained real traffic.

---

## Current Position

- **Active Phase:** Phase 3 — Honest JIT Tiering, Stdlib Performance & Verification Quality (PR 3.1 `#499`, PR 3.2 `#500`, PR 3.3 `#501` merged; PR 3.4 / Phase 3 Exit Gate ready for review)
- **Next Required Action:** Review and merge PR 3.4 (Phase 3.3b benchmarks, `ci/gen_core.py`, `models/ProcessScheduler.tla`, and Phase 3 Exit Gate), then run `/plan phase 4` (with Governance Gate design memo for `4.1` `[GATE]`).
- **Completed Foundation (archived in git history):**
  - **Phases 1–6 (`#476`–`#484`):** Evicted Desktop GUI (`mo-gui`), shipped BEAM `process` runtime
    and VOPR simulator, replaced `api ... end` with thin `HttpServer` + pure-Mo `Web`/`Mcp`/Arvo,
    eliminated `*_raw` seams, added `mo kit`/`--recipe`/Layer 4 `mo.toml` ceilings, shipped
    `mo statechart`/`mo diff` alarms/`mo bench`/`*_test.mo`/`--mutants --changed`, added multi-core
    scheduler, two-version `CodeServer` hot code swap, and `crates/mo-jit` (Cranelift).
  - **Milestone 7.1 (`#486`):** `Process.code_upgraded?` upgrade/sim separation, `Web.PubSub`/
    `Web.JobPool`/`Supervisor` swap drain fixes, atomic `0600` SQLite DB creation, and initial
    `mo serve --data DIR` root alignment (which surfaced the P8 `Command` escape addressed in
    Phase 0 below).

| Phase | Focus | Status |
| --- | --- | --- |
| **Phases 1–6 & 7.1** | Core compiler, BEAM processes, `HttpServer`, stdlib, verification CLI, JIT | Done (in git) |
| **Phase 0** | Security, Soundness & Truth Stop-Bleed | Done (`#488`–`#491`) |
| **Phase 1** | Non-Blocking I/O Reactor, Scheduler Honesty & Memory Caps | Done (`#492`–`#494`) |
| **Phase 2** | Architectural Subtraction (~25k+ LOC of duplicate/dead layers) | Done (`#495`–`#498`) |
| **Phase 3** | Honest JIT Tiering, Stdlib Performance & Verification Quality | Done (Exit Gate passed; PR 3.4 pending merge) |
| **Phase 4** | Dogfood DX Hardening (`7.2`–`7.3`) & Pre-1.0 Re-evaluation | Pending |

---

## Phase 0 — Security, Soundness & Truth Stop-Bleed

Close every confirmed sandbox escape, safe-API UB/abort hazard, and verification blind spot before
any feature or DX work resumes.

- [x] **0.1 Close Sandbox & Host Capability Escapes `[GATE]`**
  - **Fix P8 durable-store isolation (`mo serve --data DIR`):** Separate durable actor stores from
    the application's `Command`/`Files` root (or refuse `Command` at `DIR` root, since Landlock and
    Seatbelt cannot express negative exclusions). Make `is_reserved_service_store_path`
    ASCII-case-insensitive (closing macOS APFS bypasses) and verify resolved `(st_dev, st_ino)`
    against store files (closing in-root symlink bypasses).
  - **Fail closed on `Command.run`:** Flip `require_confinement` to `true` in
    `crates/mo-host/src/command.rs` unless explicitly opted out.
  - **SSRF / DNS-rebinding defense:** Validate resolved `SocketAddr`s in `crates/mo-host/src/network.rs`
    against loopback/private/link-local/IPv4-mapped-IPv6 ranges unless explicitly allowed, and
    connect to the validated address.
  - **Fix `mo run --sandbox`:** Call `Image::init_bounded` so `--max-work` bounds global
    initializers, cap parent stdout/stderr capture bytes, and move untrusted compilation inside
    the confined/rlimited boundary.
  - **Harden SQLite, `--admin-socket`, and `lib/mcp.mo`:** Switch SQLite `eval_authorizer` to a
    PRAGMA allowlist, drop `SQLITE_OPEN_MUTEX` before WAL retry sleeps, remove unsynchronized
    process-global `umask` mutation in `crates/mo-service/src/listener/mod.rs`, and replace
    `lib/mcp.mo`'s static zero-entropy `Mcp-Session-Id` with real `SecureRandom` sessions (or
    remove the fake header check) and typed error enums.

- [x] **0.2 Close Bytecode, JIT & Live-Upgrade Soundness Holes**
  - **Verified bytecode typestate:** Wrap `BytecodeFile` in opaque `VerifiedBytecode` so `mo-vm`
    and `mo-jit` accept only verified immutable bytecode (no safe-API UB from mutated `pub`
    fields).
  - **Eliminate JIT `SIGABRT` on helper panic:** Remove panicking `expect`/`assert!`/indexing in
    `jit_runtime.rs`, wrap all 39 `extern "C"` helpers in `catch_unwind` with post-`enter`
    `resume_unwind`, and map unknown `JitExit` codes cleanly to `Trap`.
  - **Verifier DoS & Layer 4 fixes:** Replace unbounded $O(N^2)$ fixpoints in
    `crates/mo-bytecode/src/verify.rs` (`compute_type_capability_masks`, `stored_closure_captures`)
    with work-budgeted worklists; check `Opcode::Sim` and per-register closure capability flow in
    `verify_module_capabilities`; support `allow = ["ReadFiles"]` with `ReadFiles.open` while
    requiring `"Files"` for mutating `Files.File` operations; check scoped capability-capturing
    closures, uncalled generic instantiations, and transitive generic forwarding in
    `mo-check/src/ceilings.rs`.
  - **Fix multi-actor upgrade split-brain:** Propagate `peer.commit_staged_upgrade()` and
    `start_prepared()` errors fail-closed (refusing the admin reply and exiting code `70` without
    promoting active generation) and verify all actor stores match on folder-only `mo serve --data`
    startup in `crates/mo-service/src/{hybrid_serve.rs,protocol/server.rs}`.

- [x] **0.3 PR CI & Honest Verification Gates**
  - **Add PR CI:** Added `.github/workflows/ci.yml` running `bash ci/check.sh rust static` plus
    targeted `drivers` and tools smoke (`check_errors.py`, `check_golden.py`, `check_lib.py --seconds 2`,
    `check_cli.py`, `check_tools.py --no-hidden`) on PRs and pushes to `main`.
  - **Close silent CI holes:** Wired Bison-vs-`mo-syntax` grammar parity (`check_rust_frontend.py --grammar-only`)
    into `ci/check.sh static`; wired `check_unicode16.py --mo-cli`, `check_codegen.py --mo-fe`, and
    `check_vm.py --mo-fe-decimals` into `ci/check.sh drivers`; added daily `--seed-start` rotation for
    `ci/check_jit_differential.py` and `MO_FUZZ_SCALE=10` in `.github/workflows/nightly.yml`; and upgraded
    `ci/check_lean_axioms.sh` to audit all 44 `MoCore` modules (4,870 theorems) via `Lean.collectAxioms`
    with escape-hatch scanning and two planted-`sorry` negative controls.
  - **Fix fuzzing & test theater:** Deleted 9 obsolete C-era `fuzz/corpus/` directories (44 binary tapes),
    rewired all 10 domain-seed directories in `crates/mo-cli/tests/corpus_replay.rs` to their real Rust/Mo
    subsystems (deleting `replay_low_level_seed`), added `MO_FUZZ_SCALE`/`MO_FUZZ_SEED` scaling plus new
    wire (`crates/mo-host/tests/wire_fuzz_tests.rs`) and 18-module stdlib
    (`crates/mo-cli/tests/stdlib_fuzz_tests.rs`) mutation/structure-aware fuzzers, and replaced the
    727-line god-test in `crates/mo-cli/tests/bench_tests.rs` with focused, strictly asserted suites
    (which uncovered and fixed `mo diff --migrate --data` passing qualified `Module.Actor` names to
    `resolve_offline_actor_store`).
  - **Exit Gate:** Negative security tests prove all P0 escapes fail closed; PR CI runs green on PR 0.3;
    `corpus_replay` exercises real target subsystems; `ci/check_lean_axioms.sh` audits all 44 `MoCore`
    modules; `bash ci/check.sh rust drivers static lean`, `ci/check_tools.py --no-hidden`, and 1,000-seed
    `ci/check_jit_differential.py` pass.

---

## Phase 1 — Non-Blocking I/O Reactor, Scheduler Honesty & Memory Caps

Make `HttpServer`, `Network`, and BEAM processes resilient under hostile concurrency and realistic
server load.

- [x] **1.1 Non-Blocking `epoll`/`kqueue` Reactor for `HttpServer` & `Network`**
  - Replaced the 50 Hz `poll(2)` loop (`http_server/poller.rs`, deleted) and blocking-pool socket
    dispatch with a pure-Rust `mio` `epoll`/`kqueue` reactor (`crates/mo-host/src/reactor.rs`)
    with 0 Hz idle CPU, `BTreeMap` timer index, synchronous listener deregister barriers, and
    multi-waiter per-fd sharing.
  - Migrated all 17 real `HttpServer` ops (`http_server/{wire,ops,mod}.rs`) onto permanently
    non-blocking accepted sockets with decoupled `rustls::ServerConnection`, total monotonic write
    deadlines (`MO_LIMIT_HTTP_SERVER_WRITE_TIMEOUT_MS`), and `cancel` propagation across all
    outbound write ops.
  - Migrated outbound `Network` client sockets (`Connect`/`Tls`/`Send`/`Recv`) onto `SocketReactor`
    (with DNS-only handoff for non-IP hostnames), reserved `BlockingPool` strictly for `Sqlite`,
    `Files`, `ReadFiles`, `Command`, and blocking DNS, and fixed stale `ConnectionPool` reuse checks.
- [x] **1.2 Offload `Opcode::Sim` & Enforce Aggregate Memory Budgets**
  - Suspended BEAM processes calling `durable actor` / `actor` (`Opcode::Sim` targeting
    `ExternalActor` or `SharedActor`) across both interpreter and Cranelift JIT with
    `MO_LIMIT_ACTOR_CALL_TIMEOUT_MS` (30 s) deadlines and pre-dispatch `AtomicBool` cancellation
    in `DurableActorHost` and `SharedActorRuntime`, preventing OS scheduler thread stalls and
    late state mutations after timeout.
  - Enforced hierarchical parent-child `HeapBudget` ceilings with single-root `LOCAL_QUANTUM`
    reclamation across all child, HTTP handler, swapped, upgraded, and `PureHostIo` heaps; charged
    mailbox and `send_wait` buffers (`ChargedBytes`), `ExitReason::Stopped` messages, and queued
    `SpawnJob` seeds (`BudgetLease`) against `--max-heap`; wired `mo serve --max-heap`; and added
    mailbox-byte conservation invariants to VOPR.
- [x] **1.3 Collapse Duplicated Schedulers**
  - Unified single-core (`crates/mo-vm/src/scheduler/{mod,ops,http,mailbox}.rs`) and multi-core
    (`crates/mo-vm/src/scheduler/multicore.rs`, 5,378 LOC deleted) into one `CoordState` +
    `WorkerRuntime` scheduler core parameterized by `ExecDriver` (deterministic single-thread VOPR
    `Sim` vs lazy multi-worker `Real`), fixing single-vs-multi divergences (`Process.code_upgraded?`,
    `Process.swap`, `--max-work` under multi-core, dead fake-op scan, `MailboxHandle.closed` atomic
    sharing, `DrainOld` force-purge worker sync, `WakeReceive`/`ReceiveClosed` state guards, and
    lock-free atomic timer counters).
- [x] **Exit Gate:** 64-connection Slowloris test leaves concurrent HTTP/SQLite traffic unaffected;
  slow durable actor calls do not stall sibling processes and timed-out calls cancel before
  mutating actor state; aggregate child+mailbox memory stops cleanly at `--max-heap` (including
  `mo serve --max-heap`); `bash ci/check.sh rust drivers` passes.

---

## Phase 2 — Architectural Subtraction `[GATE]`

Delete duplicated layers, surviving C-port fossils, and unnecessary maintenance surface (~25k+ LOC).

- [x] **2.1 Delete Hidden Third HTTP/MCP Stack (`runtime/` + `mo-service/src/protocol/`)**
  - Deleted `runtime/*.mo` (14 files, 3.9k LOC), `tests/runtime/*.mo` (9 files, 2.6k LOC),
    `crates/mo-service/src/protocol/` (4 files, 5.2k LOC including `receive_body` and the embedded
    protocol VM), and `PROTOCOL_SOURCES` in `crates/mo-service/build.rs`; replaced with a direct
    pure-Rust `#![forbid(unsafe_code)]` MCP HTTP/JSON-RPC/schema/codec/views handler in
    `crates/mo-service/src/mcp/` preserving both standalone `--port` MCP and mode-`0600`
    `--admin-socket`.
- [x] **2.2 Retire Third Concurrency Runtime (`mo-vm/src/simulation.rs`)**
  - Deleted `SharedActorRuntime`, dead `inspect_actor_state`/`eval_actor_moldable_state`/`encode_inspect_view_value`,
    `!Send` `LiveActorInner`, and bare non-durable `actor Name ... end` syntax across `grammar/mo.y`,
    `mo-syntax`, `mo-check`, `mo-lower`, `mo-vm`, `mo-service`, `mo-cli`, editors, and tests; split
    the 4,430-LOC `simulation.rs` monolith into `actor_core.rs` (shared `ActorMachine<S: ActorStore>`
    and canonical `LogRecordHeader` codec), `actor_bridge.rs`, and `actor_sim.rs`, and unified
    `mo-service/src/service_loop/` and `binary/log_record.rs` onto `mo_vm::actor_core`.
- [x] **2.3 Single-Schema Tables & Compiler/CLI De-duplication**
  - Generated canonical `Capability`, `SigDesc`, `Core*Op::prim_id()`/`host_op_id()`, and
    `CoreNativeRoute::from_native` once from `mo-def` (`crates/mo-def/build.rs`), deleted
    `crates/mo-def/defs/{core.h,text_schema.def}` and 6 dead `MO_LIMIT_*` constants, and replaced
    duplicated capability enums and hand-maintained compiler dispatch/signature tables across
    `mo-bytecode`, `mo-check`, `mo-lower`, `mo-core`, and `mo-codegen`.
  - Eliminated double `mo_core::check_program_services` across all 14 compile sites via
    `VerifiedCore<'a>` / `compile_verified_services`; split `mo-core/src/codec.rs` into always-on
    `printer.rs` and `codec-parse`-gated `parser.rs`; trimmed 7 unused C-parity subcommands and
    duplicated anchor helpers from `mo-fe`; folded `flag_help_meta` into `FLAGS_TABLE` and grouped
    `Cli` into 8 option structs in `mo-cli/src/cli.rs`; and unified 5 duplicate TOML parsers into
    `crates/mo-base/src/toml.rs`.
- [x] **2.4 Delete Dead Scripts, Duplicate Kits & Bloat**
  - Deleted `mo-test/src/strength.rs`, `--strength` CLI/fixtures/corpus & `MO_LIMIT_STRENGTH_VERSIONS`,
    all 7 orphaned C-era scripts (`ci/check_host.py`, `check_heap_numbers.py`,
    `formal/HeapFloatOracle.lean`, `check_primitives.py`, `check_sha256.py`, `ci/orb/*`), stale
    `bench/performance/results*.json` + `compare_snapshots.py`, the 11 verbatim kit copies in
    `examples/arvo-starter/` (wired via `mo.toml` path deps + `mo kit add` test), and evicted
    `api_declaration` + API clauses/types across Tree-sitter, Zed, and VS Code grammars.
- [x] **Exit Gate:** Net deletion >= 20k LOC (**-27,323 net LOC** across `b29ad9ea..HEAD`);
  `CI=1 bash ci/check.sh rust static drivers lean` all pass; `cargo llvm-cov` line coverage is
  **85.5%–100%** across core/compiler crates (`mo-def/capability.rs` 100%, `mo-base/toml.rs`
  94.15%, `mo-def` generated 92.69%, `mo-core` 90.3%, `mo-bytecode` 90.3%, `mo-codegen` 86.9%,
  `mo-lower` 85.5%) and **79.51%** workspace-wide under `cargo test` alone (remaining `mo-cli` and
  `mo-service/mcp` paths exercised via black-box `ci/check.sh drivers`).

---

## Phase 3 — Honest JIT Tiering, Stdlib Performance & Verification Quality

Fix real-world performance cliffs, stdlib algorithmic bugs, and shallow verification heuristics.

- [x] **3.1 Tiered/Shared Cranelift JIT & Bounded RSS (`DF-010`)**
  - Shared `NativeCode` (`SharedNativeCode` guarded by bytecode identity checksum) across HTTP
    scheduler and all durable actors on startup and every `mo push` (`1` instance, not
    `1 + N_actors`); dropped short-lived `JITModule` metadata immediately after
    `finalize_definitions()` via `SharedMemoryHandle` (`JITMemoryProvider`) in `trampoline.rs`;
    replaced eager load-time compilation with lock-free lazy per-function compilation + loop-backedge
    OSR (`MO_LIMIT_JIT_CALL_THRESHOLD = 32`, `MO_LIMIT_JIT_LOOP_THRESHOLD = 64`, cold code in
    `run_loop_fast`, cross-batch `Linkage::Import` native calls, eager API retained for `mo-fe`
    differential checks); added direct `mo-jit` unit tests, lazy+OSR parity tests, shared-handle
    tests, and a 10-push JIT RSS soak test.
- [x] **3.2 Stdlib Hot-Path, Splitting & Brick Bar (`DF-004`)**
  - Rewrote `lib/url.mo` (O(n) RFC 3986 path normalization, `BytesBuilder` percent encode/decode,
    byte-level validators, exposed `Url.percent_decode_form`), deleted `lib/http-server.mo`'s
    duplicate UTF-8 `percent_decode` and migrated callers to `Url`; split 2,315-line `lib/web.mo`
    into `lib/web.mo`, `lib/pub-sub.mo` (`Map`-indexed `by_topic`/`by_monitor` with `Process.swap`
    handoff), and `lib/job-pool.mo` (dropping unused `JobPoolCmd`); optimized `lib/web.mo`
    (`escape_html`, pre-split `List(RouteSegment)` routing, `Crypto.sha256` ETags); added
    `promise` suites (`http`, `http-server`, `websocket`, `mcp`, `cli`, `path`, `web`), seeded
    differential reference-model tests (`list`), and `Cli`/`Path`/`Web` fuzzing in
    `stdlib_fuzz_tests.rs`.
- [x] **3.3 Upgrade `mo diff`, `mo statechart`, `mo lsp`, `mo deps` & Benchmarks**
  - Fixed `mo diff` (alpha-normalized generic signatures, typed `AttenuationCall`/`AttenuationArg`,
    recursive `ast_fingerprint`, lexer-token-aware promise end & label rewrites, fail-closed
    `ForbidsSpliceReport`, AST test-body weakening checks), `mo statechart` (harvested state scalars
    in `Time`/`Record`/`Tuple`/`Choice` args, `(canon, now_us)` `seen_states` key), `mo test --receipt`
    (standalone `--chaos`, `code_swaps_injected`, `mo.lock` digest), `mo lsp` (single-pass cached
    `analyze_with_specs`, off-UI-thread `"mo-lsp-examples"` worker, in-process formatting), and
    `mo deps` (`MO_LIMIT_GIT_TIMEOUT_SECONDS = 120` with process-group kill + crash-recoverable
    `.mo/deps-stage/.state` journal) (`#501`).
  - Equalized `bench/performance/{compare_baselines,compare_languages}.py` (`text-processing`
    ASCII/byte parity and alternating rounds), added the 20-module `< 1s` cold-start JIT gate to
    `bench/performance/check_jit.py`, and wired `check_jit.py` into `.github/workflows/nightly.yml`.
  - Upgraded `ci/gen_core.py` (bounded self-recursion, looping multi-param `join`/`jump`, broader
    Lean-modeled pure primitives + regenerated 262 `tests/differential/lean-outcomes.json` goldens
    from Lean) and upgraded `models/ProcessScheduler.tla` (`CodeServer` two-version hot swap,
    `CodeTwoVersionBound`, `ProcessSchedulerBad{CodeGen,Reclaim}.cfg`, `Quiescent` stuttering,
    `CHECK_DEADLOCK TRUE`, and supervisor-death `supQ` cleanup).
- [x] **Exit Gate:** 20-module cold-start JIT **83.4 ms** `.mo` / **7.1 ms** `.bc` (`< 1s` target;
  compute JIT `2.58x–69.04x` faster than VM), flat RSS across 10 `mo push` swaps (`#499`),
  unbounded `Url` promises **0.301s** (`< 2s`, `#500`), 1,000-seed VM-vs-JIT differential passed
  (`0/1000` Core + `0/187` golden divergences), and `CI=1 bash ci/check.sh rust static drivers lean models`
  all passed (`check.sh finished: pass`).

---

## Phase 4 — Dogfood DX Hardening (`7.2`–`7.3`) & Pre-1.0 Re-evaluation

Resume the deferred `mo-links` external dogfood ergonomics on the hardened, slimmed architecture.

- [ ] **4.1 Prelude Hygiene, Type Ergonomics & Single-Step Migrations (`7.2`) `[GATE]`**
  - Qualify `EntryKind` (`Link`, `File`, `Folder`, `Other`) and `FileError` variants out of the
    global prelude (`DF-003`); default unconstrained diverging `if`/`case` statements to `Unit`
    (`DF-005`); allow read-only actor `calls` returning `state` and improve `mo serve --data DIR`
    missing-directory errors (`DF-012`); support single-step durable migrations without breaking
    standalone `mo check`/`mo test` (`DF-013`).
- [ ] **4.2 External Project DX, CLI & Testing Polish (`7.3`)**
  - Add optional `mo = ">=..."` version constraint and `[package] entry` in `mo.toml`,
    `mo format --check`, and cleaner multi-kit `mo kit add` (`DF-001`, `DF-006`).
  - Fix `mo doc --help` and remove 12-symbol truncation in `mo doc <Module>`, attach parameter
    names to built-in primitives, generate Reference §10.3's reserved module list from the compiler
    table, and align `Web.pubsub_stop` vs `Web.job_pool_stop` (`DF-007`, `DF-011`).
  - Include `E1404` promise timeouts in `mo test` summaries, add substring/suggestion matching to
    `mo test --only`, and evaluate `test fn` fake-fixture helpers (`DF-004`, `DF-008`).
- [ ] **4.3 External Production Bar Check**
  - Dogfood 2–3 real external services under live traffic and upgrades before opening any `1.0`
    discussion.
