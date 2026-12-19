# Mo Constitution

This document is the highest-authority product, architecture, and governance charter for Mo.
When code, older roadmaps, or agent proposals conflict with this document, this Constitution wins
unless Robert explicitly approves an amendment.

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

- Desktop GUI is permanently out of Mo Core (`Display`, `crates/mo-gui`, `lib/display.mo`,
  `DISPLAY_*` hostops, `mo install --app`, and `--inspect-socket` are evicted).
- Legacy `service` syntax remains evicted; deterministic `Actor.start` in-memory simulation is kept
  exclusively for `durable actor` tests, examples, and recovery checks.
- Keep general-purpose binary `Files.File` handles and endian `Bytes` primitives, which serve CLIs,
  storage engines, and network protocols.

### Decision 2 — Two-Role BEAM Concurrency Model

Mo commits to two clean, complementary concurrency primitives with zero `Task` VM magic hooks:

1. **`process` (dynamic BEAM actors):**
   - Lightweight green threads with isolated heaps (zero shared mutable state, zero tracing GC pauses).
   - Dynamic spawning, links, monitors, and OTP-style supervision trees ("let it crash").
   - Direct-style I/O inside processes — zero `async`/`await` function coloring.
   - **Object-capability confinement per process:** spawning a process passes only the attenuated
     capabilities you grant it, giving Mo fault isolation *and* authority isolation in one primitive.
   - Mandatory bounded mailboxes and explicit deadlines on blocking receives/calls.
   - Deterministic seeded scheduling in `mo test` for reproducible concurrency testing.
   - Two-version `CodeServer` bytecode hot code swap without dropping listeners or in-flight work.
   - Standard concurrency helpers (`Task` fan-out/fan-in, pools, workers) are written as ordinary Mo
     libraries on top of `process`, with zero VM magic hooks.

2. **`durable actor` (living state machines):**
   - Pure, SQLite-backed, `promise`-checked state machines (`(State, Time, Args) -> (State, Reply)`).
   - Deterministic replay, automatic crash recovery, offline upgrade rehearsal (`mo rehearse`), and
     typed live upgrades (`mo push`).

### Decision 3 — Thin `HttpServer` Brick & Pure-Mo Web Frameworks

- Keep one thin, capability-confined `HttpServer` transport brick in Mo Core (no compiler-hardcoded
  `api ... end` DSL or hardcoded Rust web/WebSocket/SSE hub machinery in `crates/mo-service`).
- `HttpServer` owns low-level transport only: HTTP/1.1, TLS, streaming bodies, WebSocket framing,
  SSE framing, and an in-memory zero-socket fake for `mo test`.
- Routing, middleware, FastAPI-style OpenAPI generation (via `Json.schema[T]()`), exhaustive `case`
  error-to-status mapping, WebSocket/SSE hubs, background job workers, MCP endpoints, and the Arvo
  web framework are built in pure Mo on top of Decision 2's processes.

### Decision 4 — Bytecode VM Reference + Lazy Tiered Cranelift JIT

- Keep the pure-Rust bytecode VM as Mo's canonical reference runtime.
- Be honest in CLI and docs: `mo build` produces a standalone single-binary verified bytecode bundle
  paired with the Mo runtime, not AOT native machine code.
- Keep VM dispatch and persistent collection hot paths (`List`, `Map`, `Text`) fast so cold code
  stays snappy.
- Run the pure-Rust Cranelift JIT (`crates/mo-jit`, default on JIT-enabled `x86_64` and `aarch64`
  builds) lazily per hot function (`MO_LIMIT_JIT_CALL_THRESHOLD`) with loop-backedge OSR
  (`MO_LIMIT_JIT_LOOP_THRESHOLD`), bounded page-rounded code memory (`MO_LIMIT_JIT_CODE_BYTES`),
  `catch_unwind` fallback isolation, and strict behavioral parity with the bytecode VM.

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
  owning all security-critical, cryptographic, protocol, codec, and OS primitives, with zero `*_raw`
  string-error seams and typed `enum` errors across every stdlib surface.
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
`mo diff` old-contract splice), Mo adds five deterministic primitives:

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
5. **Black-box boundary tests & diff-scoped `--mutants`:** Public-surface tests (`*_test.mo`)
   that only see `expose`d APIs and fake capabilities, plus fast
   `mo test --mutants --changed` so "able to fail" runs in seconds on touched functions.

**Stdlib Brick verification bar:** Every codec/parser Brick requires round-trip `promise`s plus
negative-space fuzzing; every stateful collection/data-structure Brick requires differential testing
against a simple reference model.

#### Layer B — Verifying Mo's own Rust compiler and VM
- Lean 4 Core (`formal/MoCore/`) + randomized pure-Core Rust-VM-vs-Lean differential testing
  (honest scope: pure sequential Mo Core + 28 of 148 `IoOp`s, plus standalone acyclic `Saved.lean`
  and `Verdict.lean`; 120 `IoOp`s, 7 primitive families, BEAM processes, Perceus RC, and JIT are
  outside Lean — see [sandbox-properties.md](design/sandbox-properties.md)).
- Unambiguous LR(1) grammar check (`grammar/mo.y` via Bison) + Bison-vs-`mo-syntax` corpus parity.
- Corpus replay (`fuzz/corpus/`) + structure-aware fuzzing + rotating VM-vs-JIT differential testing.
- Rust-level VOPR simulation for the BEAM scheduler + 4 finite abstract TLA+ `models/` (27 configs;
  explicitly bounded abstractions omitting multi-actor hybrid upgrades and multi-core threading).
- High-value audited tests only (target >= 85% coverage; delete redundant or mock-heavy tests);
  platform CI coverage (Linux + Apple Silicon macOS) is tracked in [ROADMAP.md](ROADMAP.md).

#### Agent Workflow Layer (kept OUT of the compiler)
- Cross-model adversarial review (`interrogate` / `arena` — only run-proven findings survive).
- Append-only decision trails (`show-me-your-work`) for multi-phase or autonomous runs.
- Design exploration and prose cleanup (`architect`, `why`, `unslop`).

---

## 3. Ordered Execution Roadmap

Work executes in order, one verified slice at a time, with a deep-dive `/plan` before each phase
and an approved plain-English design memo before any Governance Gate (`[GATE]`) change. Live
phases, completed milestones, deletions, and exit gates are tracked solely in
[ROADMAP.md](ROADMAP.md).
