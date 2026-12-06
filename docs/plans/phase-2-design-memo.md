# Design Memo: Phase 2 — BEAM Process Runtime & VOPR Simulator (Milestones `2.1`–`2.3`)

**Status:** APPROVED by Robert (Governance Gate passed; ready for implementation once Phase 1 passes review).
**Authority:** Implements Decision 2 and Decision 6 (VOPR) of [CONSTITUTION.md](../CONSTITUTION.md) and Phase 2 (`2.1`–`2.3`) of [ROADMAP.md](../ROADMAP.md).

---

## 1. Problem It Solves

Today Mo has pure compile-time singleton `actor` / `durable actor` state machines and a fragile VM magic-string hook in `crates/mo-vm/src/task.rs` intercepting `lib/task.mo` (`"Task."` + filename matching). It lacks dynamic concurrency with fault isolation, capability confinement per worker, backpressure, supervision trees, and deterministic multi-process simulation.

Phase 2 delivers Mo's **Role 1 concurrency primitive (`process`)** alongside `durable actor`s — giving Mo BEAM-style fault isolation **plus** object-capability authority isolation, zero `async`/`await` coloring, mandatory bounded mailboxes and deadlines, pure-Mo OTP supervision, pure-Mo `Task`, and a single-seed VOPR simulator built on the exact same scheduler as production.

---

## 2. Locked Design Choices (Ratified)

1. **Typed `Pid(Msg)` + `Mailbox(Msg)` + `Process.ask`:** Compile-time checked message protocols using ordinary Mo `enum`s and exhaustive `case` — zero new `receive ... end` control-flow syntax and zero selective-receive memory leaks.
2. **Explicit, narrowable `Processes` capability:** Zero ambient concurrency. Spawning requires `processes: Processes` (narrowable via `processes.max_children(n)`, fakeable via `Processes.simulated(seed)`). Capabilities are granted explicitly at `spawn` time only; messages carry pure data + `Pid` handles only (no capability laundering through mailboxes).
3. **Explicit backpressure & OTP supervision:** Mandatory bounded mailboxes (`default 256`, ceiling `4096`). `pid.send(msg)` returns `Result(Unit, SendError)` (`Full | Dead | TooLarge`) so `E0412` prevents silent message loss. `pid.send_wait(msg, timeout)` and fast-fail monitored `Process.ask` handle blocking/request-reply with mandatory deadlines. Supervisors live in pure Mo (`lib/supervisor.mo`).
4. **Resumable single-scheduler + bounded OS I/O pool + unified VOPR engine:** `crates/mo-vm` runs reduction-preempted `ProcessVm` instances on one clean `Scheduler` (blocking real hostops park only that Mo process on a bounded I/O thread pool). `mo test --sim` executes the **exact same `Scheduler`** with a simulated I/O driver + seeded PRNG. Per-process heaps remain non-atomic `Rc` and cross-process messages are serialized `Send` bytes, enabling clean thread-per-core multi-core scaling in Phase 6 with zero heap rewrite.

---

## 3. Architecture Overview

```mermaid
flowchart LR
    Main["Parent Process (Heap A)"] -->|"spawn(opts, fn(inbox) ...)"| Sched["Resumable VM Scheduler (reductions = 2000)"]
    Main -->|"pid.send(msg) : Result(Unit, SendError)"| Mbox["Bounded Mailbox (EncodedMessage bytes)"]
    Mbox --> Child["Child Process (Isolated Heap B + Attenuated Caps)"]
    Child -->|"Waiting(HostIo)"| IoPool["Production: Bounded OS I/O Pool (32)\nVOPR Test: Deterministic Simulated Driver (seed)"]
    IoPool -->|"Resume Pid"| Sched
    Child -.->|"Down / ExitSignal"| Sup["Pure-Mo Supervisor (OneForOne / OneForAll / RestForOne)"]
```

### Target `.mo` Ergonomics

```mo
module Main
use Process

enum Request
  Get(reply: Pid(Text))
end

fn worker(inbox: Mailbox(Request)) : Unit
  case inbox.receive(30.seconds)
    Ok(Get(reply: reply)):
      reply.send("ready") or stop "reply failed"
    Error(Process.TimedOut): Unit
    Error(Process.Closed): Unit
  end
end

fn main(processes: Processes, console: Console) : Unit
  pid = Process.spawn(processes, worker) or stop "spawn failed"
  case Process.ask(processes, pid, 5.seconds, fn(reply) Get(reply: reply) end)
    Ok(body): console.print(body)
    Error(_): console.error("worker request failed")
  end
end
```

---

## 4. Detailed Plan by Milestone (3 Ordered Verified Slices)

### Milestone `2.1` — Process Surface, Capability Confinement & Shared Contracts `[GATE]`

#### Governance Gate amendment approved by Robert

This amendment governs all three milestones. Keep the existing grammar, flat per-module case namespace (§4.2, E0043) and `SimulationError`. Resolve imported module aliases before looking up built-in cases. The approved names below require no expected-type exception.

- The [host operation table](../../crates/mo-def/defs/hostops.def) defines the exact signatures and borrow modes. In wire order, 126–137 are `Processes.{spawn, spawn_linked, open_mailbox, max_children, monitor, demonitor, link, unlink, stop, self_id, alive?, simulated}`, 138–141 are `Pid.{send, send_wait, alive?, id}`, and 142–146 are `Mailbox.{receive, receive_signal, trap_exits, len, close}`. Robert approved the source spelling `processes.stop_process(id, timeout)` (also `Processes.stop_process`). Wire operation 134 keeps the name `stop`. The keyword `stop` and the grammar stay unchanged. Only `simulated` is spec-only. Reserve 74–90 permanently. Use typed results throughout.
- Keep capability tags 0–15 unchanged and 16–17 retired. Assign `Processes = 18`, `Pid(T) = 19`, `Mailbox(T) = 20`, `MonitorRef = 21` and `ProcessId = 22`. Only Pid and Mailbox consume one additional type word. Both identifiers support Equal and Hash. ProcessId also supports Text. Register all five under the Processes ceiling. Reject every capability in durable state.
- Register the following built-ins in the checker and verify their structure in bytecode, including generic payloads. Match nested function signatures and parameterized capabilities. Enforce message safety in both the checker and bytecode validator.

```text
Process.SendError    = Full | Dead | TooLarge
Process.ReceiveError = TimedOut | Closed
Process.SpawnError   = TooManyChildren | TooManyMailboxes | InvalidOptions | Shutdown
Process.ProcessError = TooManyMonitors | TooManyLinks | InvalidTimeout | NotAlive | NotOwner
Process.ExitReason   = Normal | Stopped(reason: Text) | OutOfMemory | WorkLimit | Killed | SimulatedCrash
Process.InboxItem(Msg) = Message(Msg) | Down(monitor: MonitorRef, reason: Process.ExitReason) | Exit(from: ProcessId, reason: Process.ExitReason)
Process.SpawnOptions = struct { mailbox_capacity: Int, max_heap_bytes: Int }
```

Robert approved preserving the single-owner identity of `ApiTest.App` through Core and bytecode. Replace the anonymous callback tuple with a private nominal type. Check its construction and restrict extracted callbacks to local invocation. Reject the app at every spawn boundary, including nested captures. Ordinary tuples of safe closures remain transferable. Verify forged projection, transfer and ordinary API use without changing the public API or process host operations.

Root main runs as ProcessId(0). The scheduler owns one bounded mailbox table. Opening a mailbox returns a sendable Pid and a receive handle owned by the caller. Explicit close and final Perceus drop perform identical idempotent teardown. Detach monitors, release queued bytes, wake blocked senders with Dead and reject late sends with Dead.

Monitor registration names a caller-owned destination. For an already dead target, atomically queue Down with the last exit reason, falling back to Killed. Preserve sender FIFO across messages and Down, including a reply immediately before normal exit. Negative send_wait, receive and receive_signal durations raise the bug `negative timeout duration`. Negative stop returns Error(InvalidTimeout).

Implement `default_options`, `spawn`, `spawn_linked`, `with_mailbox`, Pid helpers and `ask(processes, target, timeout, build_msg)` in `lib/process.mo`. The pure Mo AskError cases are SendFailed(Process.SendError), AskTimedOut, WorkerExited(Process.ExitReason), SpawnFailed(Process.SpawnError) and MonitorFailed(Process.ProcessError).

Apply recursive capture checks to both spawn variants on Processes and Process and to Task callbacks (zero-based indices 1 for all and race, 1 and 2 for both, 3 for map_bounded). Snapshot and restore composite spawn graphs including safe closures. Keep message serialization strictly closure-free. Use open_mailbox and monitor for Task. Implement `Supervisor.start[C](processes, context, spec)` with `ChildSpec(C).start: fn(Processes, C) : Result(ProcessId, SpawnError)`. Pass capabilities in context so stored callbacks need no capability captures.

Verify malformed bytecode, recursive confinement, wire compatibility, ask races and cleanup, quota exhaustion, supervision and Task alongside the milestone gates and scheduler model.

#### Compile-Time Safety & Confinement (`crates/mo-check/`, `crates/mo-bytecode/`)
1. **Message-safety rule (`Pid(T)` / `Mailbox(T)`):** `T` may contain only pure data types, `Pid(U)`, `MonitorRef`, and `ProcessId`. Capturing or sending OS capabilities (`Files`, `Network`, `Sqlite`, `Command`, `Processes`, etc.), single-owner handles (`Mailbox`, `Files.File`, `Connection`, `Sqlite.Database`, `Command.Process`), closures, or `actor` handles inside `T` is a compile-time error.
2. **Spawn-capture confinement (`crates/mo-check/src/captures.rs`):**
   - **Allowed across `spawn`:** Any message-safe value, shareable/attenuated capabilities (`Args`, `Env`, `Console`, `Files`, `ReadFiles`, `Clock`, `Network`, `Sqlite`, `Command`, `SecureRandom`, `Processes`), `actor` / `durable actor` handles, recursively safe closures and composites of these values.
   - **Forbidden across `spawn` (compile-time error):** Single-owner handles (`Mailbox(U)`, `Files.File`, `Connection`, `Sqlite.Database`, `Command.Process`, `Random`, `ApiTest.App`).
3. **Package ceiling (`crates/mo-check/src/ceilings.rs`):** `Processes` covers `Pid`, `Mailbox`, `MonitorRef`, and `ProcessId`. A package with `allow = []` cannot spawn processes or hold mailboxes.
4. **Shared contracts & Lean Core:**
   - Add named bounds to `crates/mo-def/defs/limits.h`:
     - `MO_LIMIT_PROCESS_REDUCTIONS = 2000`
     - `MO_LIMIT_PROCESS_DEFAULT_MAILBOX = 256`
     - `MO_LIMIT_PROCESS_MAX_MAILBOX = 4096`
     - `MO_LIMIT_PROCESS_MAX_CHILDREN = 1024`
     - `MO_LIMIT_PROCESS_MAX_MSG_BYTES = 4 << 20`
     - `MO_LIMIT_PROCESS_IO_WORKERS = 32`
     - `MO_LIMIT_PROCESS_MAX_MONITORS = 1024`
     - `MO_LIMIT_PROCESS_MAX_LINKS = 1024`
   - `MO_LIMIT_PROCESS_MAX_MAILBOXES = 2048`
   - Update `crates/mo-def/defs/{hostops.def,ops.def,core.h,text_schema.def}`, `crates/mo-bytecode/src/{lib,verify}.rs`, `crates/mo-core/`, `crates/mo-lower/`, `crates/mo-codegen/`, `formal/MoCore/{Syntax,Prim,Text/*}.lean`, `formal/TEXT.md`, `docs/design/library.md`, `docs/design/bytecode.md`, and `docs/reference/README.md`.

---

### Milestone `2.2` — Resumable Preemptive Scheduler, Direct-Style I/O, Supervisors & `Task` Rewrite `[GATE]`

#### Resumable VM & Scheduler (`crates/mo-vm/`, `crates/mo-host/`)
- Refactor `crates/mo-vm` execution into a resumable `ProcessVm` struct (owned isolated `Heap`, `HeapBudget`, `VmStack`, `RegState`, `HostContext`, `reductions_left`).
- Implement `Scheduler` in `crates/mo-vm/src/scheduler.rs`:
  - Round-robin run queue with reduction preemption (`MO_LIMIT_PROCESS_REDUCTIONS = 2000`).
  - Per-process bounded mailbox (`VecDeque<EncodedMessage>`) with explicit `Full` / `Dead` / `TooLarge` results and `send_wait` waiter queues.
  - Per-sender FIFO delivery guarantee.
  - Bidirectional links, one-way monitors, `trap_exits`, and graceful `stop_process(id, timeout)` → forced kill escalation.
  - Immediate isolated-heap teardown on process exit (crashing or OOMing one child never corrupts or leaks memory into siblings).
  - Enforced `max_children` child-quota accounting per attenuated `Processes` handle.
- **Direct-style non-blocking I/O suspension:**
  - Blocking host operations (`Network`, `Sqlite`, `Command`, `Files`, `Clock.sleep`, and future `HttpServer`) return a suspension descriptor when invoked inside a scheduled process; the scheduler parks only that `Pid` (`Waiting(HostIo)`) and runs the OS call on a bounded worker pool (`MO_LIMIT_PROCESS_IO_WORKERS = 32`), waking the `Pid` on completion.
- **Extend `WorkerCapability` (`crates/mo-host/src/worker.rs`):**
  - Preserve all existing real capability transfers (`Files.within`, `Network.allow_hosts`, `Sqlite`, `Command`, `Clock`, `Console`, `Args`, `Env`, `SecureRandom`) AND add `Processes` child-budget transfer + `WorkerFakeCapability` sharing for all fake capabilities (`Files.in_memory`, `Clock.fixed`, `Network.fake`, `Sqlite.in_memory`, `Console.fake`, `Command.fake`, `SecureRandom.seeded`).

#### Pure-Mo Supervisors & Deletion of `Task`'s VM Hook
- **Build `lib/supervisor.mo`:** Pure-Mo OTP supervision trees supporting `OneForOne`, `OneForAll`, `RestForOne`, mandatory restart intensity limits (`max_restarts`, `within: Duration`), bounded `shutdown: Duration` per child, and ordered startup/teardown.
- **Delete `crates/mo-vm/src/task.rs` completely** (eliminating `"Task."` / `task.mo` magic interception from the VM!).
- **Rewrite `lib/task.mo` cleanly in pure Mo on `Processes`:**
  - `Task.all(processes, tasks)`, `Task.both(processes, left, right)`, `Task.race(processes, tasks)`, `Task.map_bounded(processes, items, max_concurrency, work)`.
  - Migrate every caller in `examples/`, `tools/`, `services/`, `tests/`, and `ci/` in the same wave — zero compatibility shims.

---

### Milestone `2.3` — Deterministic Seeded Scheduler, Mo VOPR (`mo test --sim`) & TLA+ Models

- **Unified VOPR Engine (`crates/mo-vm/src/scheduler.rs` + `crates/mo-test/`):**
  - `Processes.simulated(seed)` and `mo test --sim [--seed N] [--sim-runs M]` run the **exact same `Scheduler`** with `IoDriver::Simulated(Prng(seed))` and zero OS threads.
  - Virtual clock integration: when all processes are parked on timers/deadlines, the simulated scheduler deterministically advances virtual `Clock` to the next timer event (zero real-time sleeps in tests!).
  - **Adversarial fault injection:**
    1. Seeded runnable-process ordering and reduction-budget jitter.
    2. Legal cross-sender message reordering (strictly preserving per-sender FIFO).
    3. Virtual-clock timer storms and deadline edge firing.
    4. Optional duplicate-delivery mode for idempotency verification.
    5. Random message-boundary worker crash injection (`ExitReason.SimulatedCrash`) for supervised trees.
  - **Deterministic shrinking:** On any `test` or `promise` failure under `--sim`, shrink the fault/schedule decisions to a minimal failing trace and print the exact `--seed` to reproduce byte-identically.
- **Layer B Verification (`models/` + Rust VOPR Fuzzer):**
  - Write and verify `models/ProcessScheduler.tla` (covering mailbox bounds, per-sender FIFO, link/monitor delivery on exit, supervisor restart-intensity termination, and zero lost wakeups) with TLC (and inspect via `pstack` `/statechart`).
  - Add a Rust-level VOPR property fuzzer in `crates/mo-vm` directly testing `Scheduler` invariants across random process graphs and crash schedules.

---

## 5. Tradeoffs & Alternatives Considered

1. **`SimulationError` vs. `ActorError` (cleanup opportunity in `2.1`):**
   - In Phase 1.2 we deferred renaming `SimulationError` to avoid touching Lean Core twice. Since `2.1` updates `formal/` anyway, we have two clean choices:
     - *Keep `SimulationError` untouched during Phase 2* (zero unrelated churn across `lib/api.mo` and existing `actor` tests while Phase 3 is already scheduled to delete `lib/api.mo`), OR
     - *Rename `SimulationError` → `ActorError` in `2.1`*.
   - **Recommendation:** Keep `SimulationError` untouched until Phase 3 deletes `lib/api.mo` and simplifies `mo-service`, keeping Phase 2 tightly scoped to `Processes` + VOPR.
2. **Typed `Pid(Msg)` without selective receive:**
   - Avoids Erlang's unbounded-mailbox selective-receive scan footgun and keeps Mo's syntax small; `Process.ask` one-shot channels handle request-reply cleanly.
3. **Single-scheduler + I/O pool now vs. multi-core M:N now:**
   - Eliminates `Rc` → `Arc` slowdown, keeps production and VOPR on 100% identical scheduler code, and preserves a clean zero-rewrite path to thread-per-core multi-core in Phase 6.

---

## 6. Verification Plan & Exit Gates

- **Milestone `2.1` Exit Gate:**
  - `make -C grammar grammar` (zero conflicts), `sh ci/library_map.sh`, `bash ci/check.sh rust`, and Lean Core build/check pass.
  - Negative checker & bytecode-verifier tests prove: (a) OS capabilities cannot be sent inside `Pid(T)` messages, (b) single-owner handles (`Mailbox`, `Files.File`, `Connection`, `Sqlite.Database`, `Command.Process`) cannot cross `spawn`, (c) `allow = []` packages cannot spawn processes, (d) `Processes.simulated` is refused outside spec code.
- **Milestone `2.2` Exit Gate:**
  - `rg "task\.mo" crates/mo-vm/` returns 0 matches (`crates/mo-vm/src/task.rs` deleted).
  - Fault-isolation tests prove crashing/OOM/infinite-loop child processes never corrupt or starve siblings; `max_children` ceiling and `SendError.Full`/`Dead` backpressure tests pass; `Supervisor` `OneForOne`/`OneForAll`/`RestForOne` + restart-intensity escalation tests pass; direct-style concurrent I/O tests prove sleeping/blocked processes do not stall sibling processes; `bash ci/check.sh rust` and `mo test` on all `lib/`, `examples/`, `tools/`, `services/` pass.
- **Milestone `2.3` Exit Gate:**
  - Running `mo test --sim --seed N` twice produces byte-identical traces; VOPR deterministically finds intentionally planted race, lost-message, and non-idempotent bugs and shrinks them; Rust-level VOPR fuzzer passes; `models/ProcessScheduler.tla` passes TLC with zero invariant violations.
  - All Phase 2 checkboxes in `docs/ROADMAP.md` marked `[x]`, one local commit per milestone (`2.1`, `2.2`, `2.3`), zero comments in all new/modified code.
