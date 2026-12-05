# Mo Constitution

This document is the highest-authority product, architecture, and governance charter for Mo.
When code, older roadmaps, or agent proposals conflict with this document, this Constitution wins
unless Robert explicitly approves an amendment.

Snapshot baseline at ratification: [v0.9.5 Feature Map & Audit](feature-map-and-audit.md).

---

## 1. Mission, Target Workloads, and Non-Goals

Mo is a calm, statically typed, capability-secure language and runtime built for AI-authored,
long-lived software. It closes the gap between Rust (heavy compile loops, lifetime friction) and Go
(missing algebraic types, weaker isolation, weaker verification), while keeping Ruby/Elixir
readability for the moments a human reviews critical code.

**Mo is built for:**
- **Web apps and APIs:** FastAPI-style typed JSON/OpenAPI services and Rails/Phoenix-style full-stack
  frameworks written in pure Mo.
- **CLIs and internal tools:** Fast startup, clean single-binary distribution, deterministic tests.
- **Living stateful services:** BEAM-style fault-isolated actors, hot code reloading, typed upgrades,
  and deterministic crash recovery.

**Mo is explicitly NOT built for:**
- Desktop GUIs, browsers, windowing systems, or 2D/3D rendering engines.
- OS kernels, device drivers, firmware, or bare-metal embedded systems.

**Versioning principle:**
There is no race to `1.0`. The `v0.9.5` numbering was premature. Mo reaches `1.0` only after every
pillar below is cleanly implemented, verified, and pressure-tested on real-world production workloads.

---

## 2. The Six Locked Decisions

### Decision 1 — Scope & Eviction

- Evict Desktop GUI completely from Mo Core: remove `Display`, `crates/mo-gui`, `lib/display.mo`,
  all 17 `DISPLAY_*` hostops, `mo install --app`, and `--inspect-socket`.
- Remove vestigial `Simulation` capability/type entries and obsolete `service` remnants.
- Keep general-purpose binary `Files.File` handles and endian `Bytes` primitives, which serve CLIs,
  storage engines, and network protocols.

### Decision 2 — Two-Role BEAM Concurrency Model

Mo commits to two clean, complementary concurrency primitives and deletes `Task`'s VM magic-string
hook:

1. **`process` (dynamic BEAM actors):**
   - Lightweight green threads with isolated heaps (zero shared mutable state, zero tracing GC pauses).
   - Dynamic spawning, links, monitors, and OTP-style supervision trees ("let it crash").
   - Direct-style I/O inside processes — zero `async`/`await` function coloring.
   - **Object-capability confinement per process:** spawning a process passes only the attenuated
     capabilities you grant it, giving Mo fault isolation *and* authority isolation in one primitive.
   - Mandatory bounded mailboxes and explicit deadlines on blocking receives/calls.
   - Deterministic seeded scheduling in `mo test` for reproducible concurrency testing.
   - Two-version bytecode hot code swap in a later milestone.
   - Standard concurrency helpers (`Task` fan-out/fan-in, pools, workers) are written as ordinary Mo
     libraries on top of `process`, with zero VM magic hooks.

2. **`durable actor` (living state machines):**
   - Pure, SQLite-backed, `promise`-checked state machines (`(State, Time, Args) -> (State, Reply)`).
   - Deterministic replay, automatic crash recovery, offline upgrade rehearsal (`mo rehearse`), and
     typed live upgrades (`mo push`).

### Decision 3 — Thin `HttpServer` Brick & Pure-Mo Web Frameworks

- Replace the compiler-hardcoded `api ... end` DSL (`crates/mo-check/src/apis.rs`,
  `crates/mo-lower/src/apis.rs`) and hardcoded Rust server machinery (`ws_hub`, `sse_broker`,
  `sse_relay`, `SpawnJob` in `crates/mo-service`) with one thin, capability-confined `HttpServer`
  transport brick in Mo Core.
- `HttpServer` owns low-level transport only: HTTP/1.1, TLS, streaming bodies, WebSocket framing,
  SSE framing, and an in-memory zero-socket fake for `mo test`.
- Routing, middleware, FastAPI-style OpenAPI generation (via `Json.schema[T]()`), exhaustive `case`
  error-to-status mapping, WebSocket/SSE hubs, background job workers, MCP endpoints, and the Arvo
  web framework are built in pure Mo on top of Decision 2's processes.

### Decision 4 — Bytecode VM Now, Cranelift Later

- Keep the pure-Rust bytecode VM as Mo's canonical reference runtime.
- Be honest in CLI and docs: `mo build` produces a standalone single-binary bytecode bundle, not AOT
  native machine code.
- Optimize VM dispatch and persistent collection hot paths (`List`, `Map`, `Text`) to comfortably
  beat Python on real workloads.
- Add a pure-Rust Cranelift load-time JIT/AOT backend (`BeamAsm`-style) only after Processes and
  Web foundations are solid, preserving exact behavioral parity with the bytecode VM.

### Decision 5 — Stdlib, Adapted Tiger Style, Zero-Trust Supply Chain & Governance

#### Adapted Tiger Style
- **In Mo's Rust toolchain:** Zero tech debt; design before coding with back-of-the-envelope
  performance sketches; named limits on every input, queue, and buffer in
  [limits.h](../crates/mo-def/defs/limits.h); pair assertions and test both positive and negative
  space; use explicit `u32`/`u64` and compile-time size assertions on layout-sensitive VM/heap
  types; keep functions tight (~70-line guideline) and push `if`s up, `for`s down; use big-endian,
  units-last naming (`timeout_ms`, `size_bytes`, `max_retries`). Skip TigerBeetle's no-allocation
  and no-recursion rules where they fight a compiler/VM. Keep zero code comments — capture "why"
  in design memos, `promise`s, assertions, and commit messages.
- **In the Mo language:** Enforce semantic laws, mandatory deadlines, and bounded mailboxes; do not
  impose arbitrary hard line-count compiler errors on `.mo` functions.

#### Four-Layer Zero-Trust Supply-Chain Ecosystem
Because AI agents can generate routine glue code on demand, Mo minimizes third-party dependency risk
through four explicit layers:

- **Layer 0 (Zero build-time execution):** No macros, no build scripts, no install hooks.
- **Layer 1 — Bricks (`lib/`):** A robust, audited, Go-style batteries-included standard library
  owning all security-critical, cryptographic, protocol, codec, and OS primitives. Audit recent
  `lib/` additions and eliminate all `*_raw` string-error seams in favor of typed `enum` errors.
- **Layer 2 — Owned Kits:** Copy-into-your-repo scaffolds (Phoenix-auth / shadcn model) for app
  infrastructure (auth, sessions, admin, Arvo starters) that the project's agents own and inspect
  directly.
- **Layer 3 — Spec Recipes:** Shared interface signatures, capability ceilings, `examples`,
  `promise`s, and `test`s for non-security utilities. Agents synthesize the implementation locally
  and verify conformance via `mo check --recipe`, avoiding third-party code supply chains.
- **Layer 4 — Capability-Jailed Packages (`mo.toml`):** When third-party packages are used, every
  package declares an explicit capability ceiling (`allow = [...]`) and `mo diff` flags any
  authority widening.

#### Hard Human Governance Gate
Restored in [AGENTS.md](../AGENTS.md): no agent changes syntax, `crates/mo-def/defs/`, the `lib/`
module list, crate topology, or version/`1.0` claims without an approved plain-English design memo
from Robert.

### Decision 6 — Two-Layer Verification & Testing Architecture

**Core rule:** Wherever a verification practice can be deterministic, compile it into the Mo
language, type system, runtime, or CLI rather than hoping an agent follows a markdown skill. Keep
non-deterministic judgment and cross-model review in the agent workflow layer.

#### Layer A — Deterministic verification built into Mo (for every Mo program)
Built on Mo's existing foundation (capability-enforced purity, exhaustive `case`, opaque `expose`
types, `examples`, `promise` + `allows`/`forbids` anchors + vacuity detection, `--mutants`,
`--strength`, `mo diff` old-contract splice), Mo adds five deterministic primitives:

1. **`mo statechart` on real Mo actors:** Bounded state-space exploration directly over compiled
   actor bytecode, emitting a plain-English Mermaid statechart and marking any `promise` violation
   with its shortest real-code counterexample (exportable as a regression `test`). Zero separate
   TLA+ drift for Mo users.
2. **`mo diff` Trust Receipt & spec-weakening alarm:** Loudly flags deleted or relaxed `promise`s,
   `forbids` anchors, `examples`, `test`s, wire/JSON schema breaks, and widened capabilities.
   Paired with a machine-generated `mo test --receipt` summarizing exact counts, seed, vacuity,
   fault injections, and mutant kill rate.
3. **`mo bench` anti-lying benchmark harness:** Release-only execution, alternating `A/B` trials
   (minimum 5 per side), median + range reporting (refuses "faster" when ranges overlap), black-box
   sink against dead-code elimination, output-equality and zero-error checks, and deterministic VM
   instruction / allocation / RC-reuse limiter counters.
4. **Mo VOPR (`mo test --sim` / `--chaos`):** Deterministic single-seed simulation across the BEAM
   process scheduler and fake capabilities, injecting crashes at message boundaries, duplicate
   deliveries (idempotency checks), out-of-order messages, and timer storms, shrinking failures to
   the shortest message trace.
5. **Black-box boundary tests & diff-scoped `--mutants`:** Public-surface tests (`*_test.mo` /
   `test public`) that only see `expose`d APIs and fake capabilities, plus fast
   `mo test --mutants --changed` so "able to fail" runs in seconds on touched functions.

**Stdlib Brick verification bar:** Every codec/parser Brick requires round-trip `promise`s plus
negative-space fuzzing; every stateful collection/data-structure Brick requires differential testing
against a simple reference model.

#### Layer B — Verifying Mo's own Rust compiler and VM
- Lean 4 Core ([formal/TEXT.md](../formal/TEXT.md)) + randomized Rust-VM-vs-Lean differential testing.
- Unambiguous LR(1) grammar check (`grammar/mo.y` via Bison).
- Corpus replay (48+ fuzz seed directories) + structure-aware fuzzing.
- Rust-level VOPR simulation for the BEAM scheduler + synced TLA+ `models/` (audited as Mermaid
  charts via `pstack` `/statechart`).
- High-value audited tests only (target >= 85% coverage; delete redundant or mock-heavy tests).

#### Agent Workflow Layer (kept OUT of the compiler)
- Cross-model adversarial review (`interrogate` / `arena` — only run-proven findings survive).
- Append-only decision trails (`show-me-your-work`) for multi-phase or autonomous runs.
- Design exploration and prose cleanup (`architect`, `why`, `unslop`).

---

## 3. Ordered Execution Roadmap

Work executes in order, one verified slice at a time, with a design memo approved by Robert before
each phase begins. Concrete milestones, deliverables, deletions, and exit gates are tracked in
[ROADMAP.md](ROADMAP.md):

1. **Phase 1 — Clean House:** Evict Desktop GUI (`crates/mo-gui`, `lib/display.mo`, 17 `DISPLAY_*`
   hostops, `mo install --app`, `--inspect-socket`), remove vestigial `Simulation`/`service`
   remnants, and fix inaccurate docs (`README.md`, `docs/ROADMAP.md`, `mo build` description).
2. **Phase 2 — BEAM Process Runtime & VOPR:** Implement dynamic, capability-confined, supervised
   `process`es, bounded mailboxes, deadlines, deterministic seeded scheduler, VOPR crash/idempotency
   testing, and pure-Mo `Task` replacement.
3. **Phase 3 — Thin `HttpServer` & Pure-Mo Web/Arvo:** Build capability-confined `HttpServer`
   (HTTP/1.1 + TLS + streaming + WS + SSE + fake), remove `api ... end` compiler DSL and Rust
   `mo-service` web sprawl, add `Json.schema[T]()`, and rebuild Arvo in pure Mo.
4. **Phase 4 — Stdlib Audit, `*_raw` Elimination & Supply-Chain Tooling:** Audit all `lib/` Bricks,
   retire all `*_raw` string-error seams, meet Brick verification standards, and add Owned Kits,
   `mo check --recipe`, and capability-jailed `mo.toml`.
5. **Phase 5 — Deterministic Verification Suite:** Ship `mo statechart`, `mo diff` spec-weakening
   alarm and Trust Receipt, `mo bench`, black-box boundary tests, and diff-scoped `--mutants`.
6. **Phase 6 — Performance & Pressure Testing:** Optimize VM and collections to comfortably beat
   Python, add pure-Rust Cranelift backend (`BeamAsm`-style), pressure-test on real applications,
   and only then evaluate `1.0`.
