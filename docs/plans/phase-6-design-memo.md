# Design Memo: Phase 6 — Performance, Hot Code Swap, Cranelift & Pressure Testing (Milestones `6.1`–`6.4`)

**Status:** APPROVED by Robert (Governance Gate passed; ready for implementation after Phase 5 lands).
**Authority:** Implements Decision 4 and Decision 6 of [CONSTITUTION.md](../CONSTITUTION.md) and Phase 6 (`6.1`–`6.4`) of [ROADMAP.md](../ROADMAP.md).

---

## 1. Problem It Solves

Once Phases 1–5 deliver Mo's clean foundation, BEAM processes, pure-Mo `HttpServer`/Arvo web stack, zero-trust supply chain, and deterministic verification suite, four final production gaps separate Mo from `1.0`:
1. **Runtime throughput & multi-core utilization (`6.1`):** Single-core VM dispatch and persistent collection loops (`List`, `Map`, `Set`, `Text`) need systematic `mo bench`-driven optimization to comfortably beat CPython, and production processes need thread-per-core multi-core scaling.
2. **Zero-downtime live upgrades across long-lived `process`es (`6.2`):** `durable actor`s already persist across `mo push`, but long-lived `process`es (`Web.PubSub`, WebSocket rooms, supervisors) and active `HttpServer` listeners need BEAM-style two-version bytecode retention without losing static type safety or dropping active connections.
3. **Native-speed compute execution (`6.3`):** Compute-heavy Mo workloads benefit from a `BeamAsm`-style pure-Rust Cranelift load-time JIT lowering directly from verified `MOBC` bytecode — without breaking `#![forbid(unsafe_code)]` across Mo's existing 17 workspace crates or diverging from the canonical bytecode VM.
4. **Real-world proof before `1.0` (`6.4`):** Unit tests alone never justify a `1.0` claim; Mo must survive live soak tests across all three Constitution target domains and adversarial cross-model `interrogate` audits.

---

## 2. Locked Design Choices (Ratified)

1. **Single-core VM & Perceus collection fast paths + thread-per-core multi-core `Scheduler` (`6.1`):** Optimize VM dispatch and unique-owner (`Rc::strong_count == 1`) in-place RRB-tree (`List`), HAMT (`Map`/`Set`), and `Text` hot paths to comfortably beat CPython across all 4 [bench/performance/](../../bench/performance/README.md) workloads, AND upgrade production `Processes` to `N` thread-per-core work-stealing schedulers while keeping VOPR (`mo test --sim`) single-threaded deterministic.
2. **Two-version bytecode retention + safe-point loop swap + zero-drop socket handoff (`6.2`):** Keep `current` (gen `N`) and `old` (gen `N-1`) verified images in memory. Bound `HttpListener` sockets stay open across `mo push` (new connections spawn in `current`; in-flight requests finish in `old`). Long-lived processes receive `InboxItem.CodeSwap` and call `Process.swap(new_loop, state)` at their loop boundary — schema-checked via `mo-heap::saved`, preserving `ProcessId` and queued mailbox messages with zero hot-path overhead. Overlapping pushes drain up to `MO_LIMIT_UPGRADE_DRAIN_MS` (`5,000 ms`) then refuse cleanly unless `--force-purge` is explicitly passed (`ExitReason.CodePurged`).
3. **Isolated, feature-gated `crates/mo-jit` (`cranelift-jit`, `BeamAsm`-style load-time JIT) with surgical `unsafe` containment & proof-gated default (`6.3`):** All existing 17 workspace crates keep `#![forbid(unsafe_code)]` unconditionally (18 total with `mo-jit`). Only the new optional leaf crate `crates/mo-jit` contains a ~20-line audited W^X trampoline (`trampoline.rs`, `#[deny(unsafe_op_in_unsafe_fn)]`, encoding its safety invariant in `#[expect(clippy::undocumented_unsafe_blocks, reason = "...")]` with zero source comments; every other file in `mo-jit` keeps `#![forbid(unsafe_code)]`). Compiles verified `MOBC` bytecode to x86_64/aarch64 machine code calling Mo's safe `mo-heap`/`mo-prim`/`mo-host` helpers; VM stays the canonical oracle. Defaults to `jit` only after **0/1,000 VM-vs-JIT differential divergences** AND **`>= 2x` non-overlapping `mo bench` speedup**.
4. **Strict `1.0` readiness gate (`6.4`):** Execute Phase 6 as one reviewed PR per milestone (`6.1` → `6.2` → `6.3` → `6.4`). Final `1.0` requires live pressure apps across all 3 Constitution target domains, 4-axis run-proven cross-model `interrogate` audits, full `CI=1 bash ci/check.sh` green across all groups (`>= 85%` coverage, 0 `*_raw`, 0 OpenSSL/`libsqlite3`, 0 source comments), and Robert's explicit written sign-off before any `1.0.0` version bump or tag.

---

## 3. Architecture Overview

```mermaid
flowchart LR
    BC["Verified MOBC Bytecode (Gen N current + Gen N-1 old)"] --> VM["Canonical Bytecode VM (mo-vm, forbid unsafe, VOPR / rewind / statechart)"]
    BC -->|"--engine jit (x86_64 / aarch64)"| JIT["Isolated crates/mo-jit (cranelift-jit load-time IR + audited W^X trampoline)"]
    VM --> Core["Safe Rust Runtime (mo-heap Perceus RRB/HAMT, mo-prim, mo-host)"]
    JIT -->|"extern C helper table + budget yield"| Core
    Core --> Sched["Thread-Per-Core Work-Stealing Scheduler (Production) / Deterministic 1-Thread (VOPR)"]
    Push["mo push"] -->|"Zero-drop socket handoff + CodeSwap signal"| Sched
```

---

## 4. Detailed Plan by Milestone (4 Ordered Verified Slices)

### Milestone `6.1` — VM & Collection Hot-Path Optimization + Multi-Core Scheduler

- **Named limits (`crates/mo-def/defs/limits.h`):**
  - `MO_LIMIT_SCHEDULER_WORKERS_MAX = 64`
- **Single-core VM & heap optimizations (`crates/mo-vm`, `crates/mo-heap`):**
  - **Perceus unique-owner in-place mutation (`crates/mo-heap/src/{rrb,hamt}.rs`):** When `Rc::strong_count == 1`, mutate RRB-tree leaf/branch chunks and HAMT nodes in place instead of cloning spine paths on every push/set/delete.
  - **Zero-copy `Text` hot paths:** Fast ASCII/UTF-8 byte scanning, length-prefixed slicing, and reduced temporary buffer churn in `text-processing`.
  - **Tighter VM dispatch (`crates/mo-vm/src/{decode,lib}.rs`):** Compact decoded instruction layout, fused hot arithmetic/comparison-branch sequences, and borrowed-register fast paths eliminating redundant `Rc::clone`/drop pairs.
  - **Rule:** Every optimization is proven with Phase 5's anti-lying `mo bench` (alternating `A/B >= 5`, non-overlapping ranges, exact output equality) AND checked against Lean Core differential testing (zero semantic divergence).
- **Zero-`unsafe` thread-per-core multi-core `Scheduler` (`crates/mo-vm/src/scheduler/`):**
  - Spawns `N` OS scheduler worker threads (`available_parallelism().min(MO_LIMIT_SCHEDULER_WORKERS_MAX)`, overrideable via `--schedulers N`) sharing a work-stealing `SpawnSeed` queue.
  - Each spawned process is materialized on the worker thread that picks up its `Send` `SpawnSeed` (serialized via `mo-heap::saved`) and stays pinned to that worker for its lifetime with its own isolated `!Send` `Rc` heap — preserving **100% `#![forbid(unsafe_code)]`** in `mo-vm` with zero atomic refcount overhead on hot paths; cross-worker messages remain serialized `Send` byte buffers over existing mailbox channels.
  - `mo test --sim --seed N` (VOPR) continues executing on the deterministic single-threaded loop so seeds stay 100% reproducible.

---

### Milestone `6.2` — Two-Version Bytecode Hot Code Swap for `process`es `[GATE]`

- **Surface & contract updates (`crates/mo-def/defs/{hostops.def,limits.h}`, `lib/process.mo`, `docs/design/library.md`):**
  - Add `MO_LIMIT_UPGRADE_DRAIN_MS = 5000` to `limits.h`.
  - Extend `StdlibTypeId` definitions for `Process.InboxItem(Msg)` with `CodeSwap` (updating `lib/process.mo` `ask` match arms) and `Process.ExitReason` with `CodePurged`, syncing `docs/design/library.md`.
  - Add typed `PROCESS_SWAP` (`Process.swap(new_entry, state)`) and `PROCESS_CODE_UPGRADED` (`Process.code_upgraded?()`) hostops.
- **Two-version `CodeServer` & reload lifecycle (`crates/mo-vm`, `crates/mo-service`):**
  1. `CodeServer` holds at most two verified bytecode generations: `current` (`gen N`) and `old` (`gen N-1`).
  2. On `mo push`:
     - Compiles, verifies bytecode, runs `mo diff` contract checks + durable actor migrations atomically.
     - Promotes new image to `current` (`gen N`) and previous `current` to `old` (`gen N-1`).
     - **Zero-drop `HttpListener` handoff:** Existing bound TCP/TLS listener sockets stay open and dispatch all new connections immediately onto `current`, while in-flight request processes complete cleanly in `old`.
     - Delivers `InboxItem.CodeSwap` to all active `old` processes.
  3. When a long-lived process calls `Process.swap(new_loop, state)` at its loop boundary:
     - Runtime verifies `state` + `Mailbox(Msg)` wire schemas against `current` using `mo-heap::saved`.
     - Resets the process's call stack cleanly onto `new_loop(migrated_state)` in `current`, keeping its exact `ProcessId`, monitors, links, and every queued message in its `Mailbox`.
  4. **Overlapping push protection:** If a new `mo push` arrives while `old` processes still exist, wait up to `MO_LIMIT_UPGRADE_DRAIN_MS` for them to exit or swap; if any remain, refuse the push cleanly (listing pinned `ProcessId`s) unless `--force-purge` is passed (terminating stubborn `old` processes with `ExitReason.CodePurged`).
- **VOPR integration:** `mo test --sim` supports injecting `CodeSwap` events mid-run to deterministically verify zero dropped messages and clean state handoff.

---

### Milestone `6.3` — Pure-Rust Cranelift Load-Time JIT Backend (`crates/mo-jit`) `[GATE]`

- **Workspace crate addition (Governance Gate #4):** Add one leaf crate `crates/mo-jit` gated behind Cargo feature `jit` (so `--no-default-features` / VM-only builds remain 100% `#![forbid(unsafe_code)]`).
- **Named limits (`crates/mo-def/defs/limits.h`):**
  - `MO_LIMIT_JIT_CODE_BYTES = (64 << 20)`
  - `MO_LIMIT_JIT_FUNCTIONS = 16384`
- **Strict `unsafe` containment:**
  - All 17 non-JIT workspace crates remain `[lints] workspace = true` and `#![forbid(unsafe_code)]` unconditionally (`ci/check_rust_frontend.py` enforces 17/17 strict crates plus `crates/mo-jit` isolation).
  - Inside `crates/mo-jit`, every module except `trampoline.rs` keeps `#![forbid(unsafe_code)]`; `unsafe` is permitted **solely** in `trampoline.rs` (~20 lines, `#[deny(unsafe_op_in_unsafe_fn)]`, recording its safety invariants in `#[expect(clippy::undocumented_unsafe_blocks, reason = "...")]` so `ci/check_no_comments.py` stays 100% comment-free) to invoke finalized W^X-protected `cranelift-jit` code pointers.
- **`BeamAsm`-style lowering from verified `MOBC` (`crates/mo-jit/src/`):**
  - Targets `x86_64` and `aarch64` directly from already-verified `BytecodeFile` (zero compiler/verifier duplication; works seamlessly with `mo run`, `mo serve`, `mo build`, and `6.2` two-version hot swap).
  - Emits inline machine code for integer/float/bool arithmetic, register moves, branches, loops, local calls, and reduction-counter decrements (`work_remaining == 0` yields cleanly back to the `Scheduler` at every loop backedge and call!).
  - Calls back into safe Rust helpers via a fixed `extern "C"` runtime table for `mo-heap` allocations, Perceus RC/reuse (`Reset`/`Reuse`), `mo-prim` primitives, `mo-host` hostops, and defect/limit traps.
  - **Canonical oracle:** `mo-vm` remains the reference runtime and continues executing `mo test --sim`, `mo rewind`, `mo statechart`, and coverage.
  - **CLI & default gate:** `--engine vm|jit` selects the engine. `jit` becomes the default production engine on `x86_64`/`aarch64` **only after** passing the 1,000-seed VM-vs-JIT differential suite with **0 divergences** AND proving a non-overlapping `>= 2x` `mo bench` speedup over the `6.1` optimized VM.

---

### Milestone `6.4` — Real-World Pressure Testing & `1.0` Evaluation `[GATE]`

1. **Three real-world pressure apps (dogfooding every Phase 2–6 feature, zero workarounds):**
   - **Full-stack Arvo web app:** Built via `mo kit add arvo-auth` + `arvo-web` + `worker-pool`, `HttpServer` (TLS), `Web.PubSub` (SSE/WS), supervised `Jobs`, OpenAPI 3.1 `/docs`, zero-socket `WebTest`, plus a live HTTP/WS load soak test across `mo push` proving 0 dropped requests.
   - **Daily-driver CLI tool:** Standalone `mo build` binary using `Processes` multi-core parallel work, `Files`/`Command` confinement, `Json`/`Toml`/`Compress`/`Crypto`, verified via `*_test.mo` black-box boundary tests, `mo test --mutants --changed`, and `mo bench`.
   - **Long-running living stateful service:** `mo serve --data DIR` running `durable actor` + pure-Mo `Mcp.server` over `HttpServer` (`services/task-queue` + sustained load), verified by `mo statechart` (0 violations), VOPR `mo test --sim --chaos` (1,000+ seeds, 0 crash/idempotency bugs), `mo diff` Trust Receipt (`exit 0`), and live `mo push` schema migration + two-version hot swap.
2. **4-axis cross-model `interrogate` audits (run-proven findings only; every confirmed bug fixed with a regression test):**
   - Capability confinement, `mo.toml` ceilings, `mo-bytecode` verifier & `Command` sandboxing.
   - Compiler, VM & `crates/mo-jit` soundness (1,000-seed Lean Core differential + 1,000-seed VM-vs-JIT differential + `fuzz/corpus` + resource-limit DoS).
   - Stdlib Bricks & `kits/` security (crypto, auth/CSRF/sessions, HTTP/WS/SSE parsing, SQLite).
   - Upgrade & durability invariants (`mo push`, `mo rewind`, `mo rehearse`, two-version hot swap under VOPR `--chaos`).
3. **Final `1.0` readiness gate:**
   - `CI=1 bash ci/check.sh` green across all groups (`rust`, `drivers`, `bench`, `lean`, `static`, `models`), workspace coverage `>= 85%`, 0 `*_raw` ops, 0 OpenSSL / system `libsqlite3` links, 0 source comments.
   - **Explicit written approval from Robert** before bumping `crates/mo-def/defs/version.def` to `1.0.0` or tagging `v1.0.0`.

---

## 5. Tradeoffs & Alternatives Considered

| Choice | Chosen Approach | Alternative Considered | Why Chosen Wins |
| --- | --- | --- | --- |
| Multi-core timing | Include thread-per-core work-stealing scheduler in `6.1` alongside VM/collection fast paths | Defer multi-core past `1.0` | Phase 2 already isolated per-process `Rc` heaps + `Send` messages specifically for this; prevents shipping `1.0` web/process services stuck on 1 CPU core. |
| Hot swap mechanism | Two-version retention + safe-point `Process.swap` (`CodeSwap` signal + `mo-heap::saved` schema check) + zero-drop listener handoff | Implicit Erlang mid-stack qualified-call jumps | Keeps static struct layouts, bytecode verification, and Perceus reuse 100% sound with zero hot-call overhead while still guaranteeing zero dropped HTTP connections and zero lost mailbox messages. |
| Cranelift & `unsafe` | Isolated feature-gated `crates/mo-jit` (`cranelift-jit`, ~20-line audited W^X trampoline); all other 17 crates stay `#![forbid(unsafe_code)]`; earn-its-keep `>= 2x` gate | AOT-only (`cranelift-object` + system `cc`/`ld`) OR skip Cranelift pre-`1.0` | Delivers `BeamAsm`-style zero-linker JIT that accelerates `mo run` and `mo push` hot swaps while keeping `unsafe` surgically quarantined and VM-only builds 100% `forbid(unsafe_code)`. |
| `1.0` release gate | 3 real-world soak apps + 4-axis cross-model `interrogate` audits + full `CI=1` green + explicit Robert sign-off | Unit/integration CI suite only | Catches real boundary, concurrency, confinement, and hot-swap bugs before anyone trusts Mo `1.0`. |

---

## 6. Verification & Exit Gates

- **Milestone `6.1` Exit Gate:**
  - Alternating `mo bench` + `bench/performance/` results prove non-overlapping wins over CPython across `cold-start`, `text-processing`, `list-building`, and `map-updates`.
  - Multi-core scaling benchmark proves parallel `Processes` speedup across cores with zero data races and 100% deterministic single-thread VOPR `--sim` reproducibility.
  - 1,000-seed Lean Core differential check passes with 0 divergences.
- **Milestone `6.2` Exit Gate:**
  - Live `HttpServer` + `Web.PubSub` + `durable actor` soak test across repeated `mo push` upgrades proves **0 dropped requests** and **0 lost mailbox messages**.
  - Overlapping-push negative tests prove drain-timeout refusal and explicit `--force-purge` (`ExitReason.CodePurged`) behavior.
  - VOPR `--sim` tests injecting `CodeSwap` mid-workload pass across 1,000 seeds.
- **Milestone `6.3` Exit Gate:**
  - Audit verifies `#![forbid(unsafe_code)]` holds across all 17 non-JIT crates and `unsafe` inside `crates/mo-jit` is strictly confined to `trampoline.rs`.
  - 1,000-seed VM-vs-Cranelift differential suite passes with **0 divergences** (including Perceus reuse, work limits, preemption yields, defects, and edge arithmetic).
  - `mo bench --engine vm` vs `--engine jit` proves `>= 2x` non-overlapping speedup before `jit` becomes default.
- **Milestone `6.4` Exit Gate:**
  - All 3 domain pressure apps pass live soak + `mo statechart` + VOPR `--chaos` + `mo diff` + `mo test --receipt`.
  - All 4 cross-model `interrogate` audit reports have 0 unresolved P0/P1 findings.
  - `CI=1 bash ci/check.sh` passes all groups (`rust`, `drivers`, `bench`, `lean`, `static`, `models`) with `>= 85%` coverage.
  - Explicit written sign-off from Robert prior to any `1.0.0` version bump or tag.
