# Mo Vision, Ecosystem Gap Audit & Phased Architecture Roadmap

> *"Make developers say: 'How did we ever work without this? Where has this been my entire life?'"*

This document captures the full architectural gap audit, the seven category-defining breakthroughs unlocked by Mo's core invariants, the ecosystem multiplier analysis across every Mo project (`MoDB`, `Arvo`, `MoBrowse`, `Mosh`, `Motet`, `Vellum`, `Danaflow`), and the concrete phased roadmap from `v0.6.1` forward.

---

## 1. Executive Thesis: Mo's Structural Unfair Advantage

Mainstream languages (Rust, Go, TypeScript, Python, Java) cannot bolt on true deterministic time-travel, sandboxed dependency security, zero-I/O crash-to-test generation, or verifiable live upgrades because side effects can happen anywhere inside any function or third-party package.

Mo already possesses the three architectural primitives that make these capabilities feel *inevitable*:

1. **Total Capability Purity ([`crates/mo-def/defs/hostops.def`](../../crates/mo-def/defs/hostops.def)):** Outside-world effects only enter through explicit capability parameters (`Files`, `ReadFiles`, `Network`, `Sqlite`, `Command`, `Clock`, `Random`, `SecureRandom`, `Display`, `Env`, `Args`, `Console`, `Actor`). Every pure function is genuinely pure. Every effect has both a real OS implementation and a first-class fake/in-memory implementation.
2. **Value Semantics + Perceus RC + In-Place Reuse:** Data structures are immutable values backed by reference counting (`crates/mo-heap/`) and static reuse inference (`crates/mo-codegen/`), eliminating aliased mutation hazards during replay, snapshotting, and actor message passing.
3. **Formal Mo Core & Pure-Rust Toolchain:** Single-binary pure safe Rust toolchain (`#![forbid(unsafe_code)]`, zero OpenSSL, zero system `libsqlite3`) paired with a Lean 4 formal semantics (`formal/`), verified bytecode (`crates/mo-bytecode/`), executable specs (`promise`/`examples`/`test`), and live upgrade machinery (`crates/mo-upgrade/`).

**The Gap Today:** Mo built these extraordinary foundations for standalone MCP `service` blocks and offline unit tests, while real-world software built on Mo — `MoDB`, `Arvo`, `MoBrowse`, `Mosh`, `Motet`, `Vellum`, `Danaflow` — increasingly lives on `api` servers, `actor`s, SQLite, `Display` desktop windows, and large multi-module graphs that hit sharp bugs, performance cliffs, missing stdlib primitives, and tooling gaps.

Bridging that gap gives us four pillars:
- **Pillar 1:** Fix silent production bugs and unlock 5×–20× immediate runtime speed.
- **Pillar 2:** Build the category-defining "so obvious it feels like magic" capabilities that no other language can match.
- **Pillar 3:** Eliminate daily developer & Ecosystem friction (language/stdlib/IDE/package/desktop/platform ergonomics).
- **Pillar 4:** Deliver native Cranelift speed, single-binary distribution, SMT proofs, and browser/edge deployment.

---

## 2. Pillar 1 Audit: Verified Bugs, Concurrency Traps & Performance Cliffs

All 10 findings below were verified directly against the codebase (and cross-referenced with real ecosystem benchmarks such as `MoDB`'s `BENCHMARKS.md` and `FRICTION.md`):

| # | Area | Exact Root Cause | Real-World Impact | Phase |
| --- | --- | --- | --- | --- |
| **1** | **Live `api` actors lose state & kill concurrency** | [`crates/mo-service/src/api_server.rs`](../../crates/mo-service/src/api_server.rs): `target_workers = if has_actors { 1 } else { ... }`, `WorkerCache` held only `(gen_id, image)`, and `dispatch_vm_request` called `proc.make_live_actor(...)` fresh from initial state on every request; `job_worker_main` didn't construct `Capability::Simulation` at all (`UnimplementedCapability`). | Any `api` with an `actor` reset state every HTTP request, collapsed server concurrency to 1 worker, and crashed background jobs taking actors. | **Phase 1A** |
| **2** | **20 ms `accept()` polling sleep** | [`crates/mo-service/src/api_server.rs`](../../crates/mo-service/src/api_server.rs): non-blocking `listener.accept()` slept `Duration::from_millis(20)` on `WouldBlock` instead of polling via `rustix::event::poll`. | Added up to 20 ms latency floor on requests (directly matching `MoDB` `ShopApi` p50 = `20.1 ms` / `386 req/s`). | **Phase 1A** |
| **3** | **HTTP keep-alive worker starvation** | [`crates/mo-service/src/api_server.rs`](../../crates/mo-service/src/api_server.rs): each worker stayed pinned in `serve_connection` blocking on `stream.read` up to 15 s (`MO_LIMIT_API_KEEPALIVE_IDLE_US`) per idle client. | Opening `MO_LIMIT_API_WORKERS` (8) idle keep-alive tabs starved all workers until idle timeout expired. | **Phase 1A** |
| **4** | **No per-worker SQLite pooling + global open/close mutex** | [`crates/mo-host/src/sqlite.rs`](../../crates/mo-host/src/sqlite.rs), [`crates/mo-lower/src/apis.rs`](../../crates/mo-lower/src/apis.rs), [`crates/mo-service/src/api_server.rs`](../../crates/mo-service/src/api_server.rs): `sqlite db from "path"` lowered to per-request `SqliteOpen` under process-wide `SQLITE_OPEN_MUTEX` + full WAL init/teardown on every request/job despite docs describing pooling. | Severe throughput bottleneck under concurrent HTTP SQLite traffic. | **Phase 1A** |
| **5** | **`HeapBudget` `Arc<Mutex<...>>` on every alloc & drop** | [`crates/mo-heap/src/lib.rs`](../../crates/mo-heap/src/lib.rs): every `HeapNode` cloned `HeapBudget` (`Arc<Mutex<BudgetInner>>`) and acquired a `Mutex` on every allocation and every `Drop`. | Massive overhead inside tight loops (`MoDB` B+Tree scans, `MoBrowse` DOM/CSS/layout, VM execution). | **Phase 1A** |
| **6** | **VM allocates per call/op & double-dispatches scalars** | [`crates/mo-vm/src/lib.rs`](../../crates/mo-vm/src/lib.rs), [`crates/mo-vm/src/number.rs`](../../crates/mo-vm/src/number.rs): each `Frame` allocated two `Vec`s (`regs`, `states`); `Call`/`TailCall` allocated `call_args`, `new_regs`, `new_states` (`TailCall` did not reuse frame memory); `Prim`/`Host`/`Sim`/`Construct`/`MakeCase`/`MakeClosure`/`Reuse` allocated temp `Vec`s; scalar ops cloned `Value` and double-matched. | Contributes heavily to the 11.6×–28.8× pure-Mo compute gap vs C SQLite (`MoDB` 100k benchmarks). | **Phase 1A** |
| **7** | **Hardcoded SipHash key in `Heap::new`** | [`crates/mo-heap/src/lib.rs`](../../crates/mo-heap/src/lib.rs): `hash_key: [0x0706_0504_0302_0100, 0x0f0e_0d0c_0b0a_0908]`. | HashDoS vulnerability for HTTP servers placing untrusted keys into `Map`/`Set` (must stay shared process-wide so `Image` globals and `HeapNode::hash_cache` stay consistent). | **Phase 1A** |
| **8** | **Silent $O(N^2)$ cliff in `List.group_by`** | [`lib/list.mo`](../../lib/list.mo): `members = groups.get(k) or []; groups = groups.set(k, members.append(item))` held a second `Rc` inside the map during `append`, disabling Perceus in-place reuse and copying the entire bucket on every append. | Quadratic blowup grouping large lists (note: long-term stdlib/compiler should also expose `Map.take` / pattern extraction so bucket updates are zero-overhead). | **Phase 1A** (+ `Map.take` in **Phase 1B**) |
| **9** | **`mo diff FILE` Git `HEAD` mode skips `mo.toml`** | [`crates/mo-upgrade/src/diff.rs`](../../crates/mo-upgrade/src/diff.rs): `materialize_git_head` filtered `if !name.ends_with(".mo") { continue; }`. | Single-file `mo diff main.mo` failed on any repo using `mo.toml` package imports. | **Phase 1A** |
| **10** | **Editor grammar & syntax drift** | [`editors/vscode/syntaxes/mo.tmLanguage.json`](../../editors/vscode/syntaxes/mo.tmLanguage.json), [`editors/tree-sitter-mo/grammar.js`](../../editors/tree-sitter-mo/grammar.js): missing `static`, `scope`, `job`, module-qualified `Module.fn` in `auth`, and built-ins `Display`/`SecureRandom`/`Crypto`/`Date`. | Broken syntax highlighting on modern `api` and `Display` code. | **Phase 1A** (VS Code) / **Phase 1B** (`tree-sitter-mo` CLI regen) |

---

## 3. The 7 Category-Defining Breakthroughs

These are the "so obvious it feels like magic" inventions uniquely enabled by Mo's architecture.

### Breakthrough 1 — Universal Capability Flight Recorder, Time-Travel Replay & Auto-Test Generation

**Why Mo uniquely makes this effortless:** Every single bit of external nondeterminism in any Mo program — wall clock, PRNG, CSPRNG, HTTP/TCP sockets, SQLite queries, file reads/writes, CLI arguments, env vars, subprocess outputs, OS window events, and actor replies — crosses a single choke point (`crates/mo-def/defs/hostops.def` + `Opcode::Sim`). Pure bytecode execution in between is 100% deterministic.

**Architecture:**
1. **`mo record` / `--record=DIR` (Runtime Flight Recorder):**
   - Lightweight recorder ring-buffer / stream attached to `HostContext` and `SharedActorRuntime`.
   - Captures: program/bytecode SHA-256 digest, initial args/env/root digest, monotonic hostop sequence numbers + serialized canonical `mo_heap::saved` inputs & replies + actor turn order.
   - Emits compact `.motrace` artifacts (typically KB-sized per request or session!) automatically on `api` 5xx / defects / `--record`, `mo run --record`, `mo test` failures, or `Display` crashes.
2. **`mo replay FILE.motrace --to-test` (Magic Feature):**
   - Translates any recorded `.motrace` (from production `api` failure, `MoDB` corruption report, `Mosh` tool glitch, or `Display` UI bug) into a standalone, human-readable, zero-I/O `test "..."` block populated with Mo's real fakes (`Files.in_memory`, `Network.fake`, `Sqlite.fake`, `Clock.fixed`, `Random.seeded`, `Display.scripted`, `Simulation.start`)!
   - One command turns any bug in production into a permanent deterministic regression test that runs in milliseconds offline.
3. **`mo rewind FILE.motrace` + Constrained 6-Tool Time-Travel MCP:**
   - Because trace replay is bit-exact, stepping backward is checkpoint-based re-execution (VM snapshot checkpoints every $K$ instructions using value semantics / Perceus immutable values).
   - Interactive CLI/TUI + **6-tool Time-Travel MCP** for coding agents (`Mosh`, Claude Code, Codex, Cursor):
     - `rewind_state` — inspect trace metadata, step count, defect frame, active locals.
     - `rewind_back(steps)` / `rewind_goto(step)` — jump backward/forward deterministically.
     - `rewind_watch_var(expr)` — binary-search backward to the exact instruction/function where a variable changed or invariant first violated.
     - `rewind_inspect(val_path)` — structured inspection (with Moldable viewers from Breakthrough 3).
     - `rewind_verify_fix(candidate_source)` — replay the exact failure trace against patched code (with `mo diff` schema compatibility if state changed) to prove the fix resolves the incident before shipping!

### Breakthrough 2 — First-Class Deterministic Chaos & Crash Simulation (`mo test --chaos`)

Every serious distributed/storage project in Mo ends up hand-rolling its own chaos simulator (`MoDB` built a custom `enum Disk { Mem, Fs }` page-tearing simulator in pure Mo because stdlib `Files.in_memory` lacked crash semantics).

**Upgrade Mo's built-in fakes into a seeded deterministic FoundationDB-style simulation harness:**
- **Crash-aware `Files.in_memory`:** Tracks dirty vs `fsync`-flushed buffers per open file/directory; on simulated crash/power-loss (with seed $S$), drops/reorders/partially-tears un-flushed writes at sector/page granularity, returning a fresh `Files` representing the post-reboot disk image.
- **Fault-injecting `Network.fake` & `Sqlite.fake`:** Seeded packet/connection drops, `TIMEOUT`, truncated responses, `BUSY`/`IOERR` injection, clock skew/jumps on `Clock.fake`.
- **Deterministic multi-worker interleaving in `ApiTest`:** Exhaustively or seed-randomly interleaves concurrent HTTP route calls, `job` ticks, and `actor` turns against shared `Files`/`Sqlite`/`actor` state.
- **Automatic minimal shrinking:** Reuses Mo's existing recipe shrinker so `mo test --chaos --seed 42` prints the minimal 3-step failure sequence + one-click `--to-test` reproducer.

### Breakthrough 3 — Unified Living Control Plane Across `api`, `actor`, `service`, and `Display`

Today `mo query`, `mo fetch`, `mo push`, `mo rehearse`, failure ring-buffers, and `--admin-socket` live *only* on MCP `service` blocks — while real apps (`Arvo`, `Vellum`, `Motet`, `Mosh`, `Danaflow`, desktop `MoBrowse`) run on `api` + `actor` + `Sqlite` + `Display`.

**Unify them:**
1. **`mo serve` (`api` + `actor`) control plane:** Mode-`0600` `--admin-socket` and opt-in local `/__mo` developer inspector exposing live route latencies, active keep-alive/SSE/actor mailboxes, recent `.motrace` failure captures, SQLite query timings, `mo query` live read-only inspection, and `mo push` typed live code + actor state hot-upgrade!
2. **`durable actor Name ... end` in `api`:** Opt-in persistent actors backed by `sim-store`-style SQLite snapshots + write-ahead logs with automatic recovery across restarts and `mo push` upgrades — giving single-binary Mo apps durable in-process stateful actors alongside SQLite/MoDB.
3. **Live `Display` Inspector (`--inspect-socket`):** Live read-only inspection of current `draw` tree, element hit-test boxes, FPS/frame timings, input event replay log, and hot CSS/layout state inspection (transformative for `MoBrowse` & `Vellum`).
4. **Moldable Custom Inspector Projections (Glamorous Toolkit style):** Just like `Json` / `Show`, allow domain types (e.g., `MoDB.Page`, `MoBrowse.DomNode`, `Mosh.Turn`) to define structured `InspectView` tables/trees/graphs/diffs surfaced automatically in `--admin-socket`, `/__mo`, `mo replay`, and agent MCP!

### Breakthrough 4 — Capability-Locked Supply-Chain Immunity (`mo.toml` + `mo.lock`)

Most ecosystems discover malicious package updates after they steal SSH keys or exfiltrate env vars. Mo's explicit capability types make **supply-chain immunity** a static compiler check:
- Extend `mo.toml` + `mo.lock` for versioned/Git/registry packages with exact SHA-256 content pinning and offline vendoring (`mo deps vendor`).
- Declare capability ceilings per dependency:
  ```toml
  [dependencies]
  modb = { git = "...", tag = "v0.9.0", allow = ["Files", "Clock"] }
  decimal-utils = { git = "...", tag = "v1.2.0", allow = [] } # 100% pure: cannot touch I/O, network, env, or disk!
  ```
- **Compile-time enforcement (`mo check`, `mo deps update`):** A dependency with `allow = []` *provably cannot import or invoke any capability*, even via transitive dependencies or updated patch versions. Attempting to escalate capabilities (e.g., an upstream bump adding `Network` or `Env`) is a hard compiler error with exact call-site attribution.

### Breakthrough 5 — Powerbox OS Dialogs & GPU-Accelerated `Display`

1. **Fix the broken `Display` <-> `Files` capability split ([`crates/mo-gui/src/dialogs.rs`](../../crates/mo-gui/src/dialogs.rs)):**
   - Currently `Display.open_file_dialog` returns a raw filesystem `Text` path — which P8-confined `Files` immediately rejects with `NotAllowed`!
   - Replace/augment with **Powerbox capability-minting dialogs**: `pick_open_file`, `pick_save_file`, `pick_folder` return `Result(Option(Files.File), ...)` / `Result(Option(Files), ...)` backed by user-consented `OwnedFd` handles (`RealFolder` / `RealOpenFile`) so sandboxed GUI apps (`Vellum`, `MoBrowse`) can open user-chosen files *without* widening root ambient filesystem authority.
   - Replace blocking `osascript` / `zenity` subprocess spawning with native non-blocking OS file dialogs and event-loop integration.
2. **Real Desktop App Parity in [`crates/mo-gui/`](../../crates/mo-gui/):**
   - Retained `ImageId` / texture atlas upload & cache (instead of decoding RGBA pixels per `draw` frame — huge win for `MoBrowse` page scrolling!).
   - `font_family` support in `measure_text`, font enumeration, native OS menu bars & accelerators, IME composition (`Preedit`), cursor shapes, HiDPI scale factor queries, drag-and-drop files (yielding capability-scoped `ReadFiles`!), and AccessKit accessibility tree (`crates/mo-gui` already targets safe Rust desktop apps).
   - Hardware-accelerated GPU backend (`wgpu` / Vello) alongside `tiny-skia` software fallback + headless pixel-snapshot testing in `Display.scripted`.

### Breakthrough 6 — Hybrid SMT + Branch-Guided `promise` Prover & Compiler-Verified Perceus `in_place`

1. **Phase 1 — Branch-Guided `promise` Falsification:** Harvest literal constants, boundary conditions, and branch predicates from Mo Core directly into `mo-test`'s seeded input generator + coverage-guided mutational fuzzing so edge cases (`0`, `-1`, `i64::MIN`, boundary lengths, parser tokens) are hit in milliseconds rather than random brute force.
2. **Phase 2 — Optional SMT Verification (`mo check --prove`):** Encode pure scalar/choice/record Mo Core functions + `promise` contracts to SMT-LIB (via pure-Rust solver / optional external Z3): reports `PROVED ∀ inputs` or emits an exact concrete counterexample turned into a failing `examples` case.
3. **Perceus Visibility & Contracts:**
   - `mo check --reuse`: report static RC drops, `RESET`/`REUSE` pairs, and unexpected deep-copy sites.
   - `mo lsp` inline hints (`♻ in-place` vs `⚠ clones xs`).
   - Opt-in `in_place` / unique parameter/loop annotations for hot storage & layout code (`MoDB` B+Tree nodes, `MoBrowse` arenas) so an accidental second reference becomes a compile-time diagnostic instead of a silent $O(N^2)$ regression.
   - `mo diff` regression alert when a hot-path function loses in-place reuse.

### Breakthrough 7 — Unified Incremental Compiler Brain (`mo lsp` + `mo mcp`) + Cranelift JIT/AOT + Native `mo build` + Pure-Mo Wasm

1. **Incremental Content-Addressed Compiler & Raising `E1152` Limits:**
   - Replace monolithic whole-program re-checking/lowering on every keystroke with Salsa-style content-addressed module + monomorphized instance caching (solving the `E1152` `MO_LIMIT_LOWER_WORK` budget ceiling already hit when `Arvo` combines `MoDB + Auth + MoBrowse` in a single unit!).
   - **Built-in `mo lsp`:** Sub-20 ms diagnostics, go-to-definition, hover types/docs/abilities, find-references, rename, `mo fix` code actions, Perceus reuse hints, AND **live inline `examples` evaluation** as you type!
   - **Built-in `mo mcp --stdio`:** Gives coding agents (`Mosh`, Claude Code, Codex, Cursor) structured compiler queries (`mo_check`, `mo_symbols`, `mo_type_at`, `mo_fix`, `mo_test`, `mo_diff`, `mo_replay`), eliminating fragile CLI stdout scraping.
   - **Single source of truth for grammars:** Generate Tree-sitter (`grammar.js`), TextMate, and Bison rules cleanly alongside CI checks.
2. **Cranelift JIT/AOT over Verified `.bc` + True Single-Binary `mo build`:**
   - Compile verified `MOBC` bytecode directly to native machine code via Cranelift (pure Rust, zero LLVM/C++ toolchain dependency), preserving 100% of Perceus RC, overflow/defect checks, stack/heap/work accounting, and Lean equivalence tests — closing the 11.6×–28.8× compute gap on `MoDB`, `MoBrowse` layout/JS, and benchmarks.
   - `mo build --out app`: emits a true standalone native ELF/Mach-O/PE executable (embedded `.bc` + ahead-of-time compiled code + runtime + static assets), requiring *zero* external `mo` binary at deploy time (replacing shell-script launcher wrappers in `crates/mo-cli/src/install.rs`).
3. **Pure-Mo-to-Wasm (`mo emit --target=wasm`):**
   - Compile pure `#![no_io]` Mo modules (`Decimal` billing rules, validators, shared schemas, `MoDB` client sync/conflict logic, `Changeset`) to standalone Wasm + TypeScript `.d.ts` bindings so `Arvo` React frontends and Mo backends share one source of truth.

---

## 4. Earned Language, Stdlib, Runtime & Platform Ergonomics

Grounded directly in `modb/FRICTION.md`, `examples/arvo-starter/routes.mo`, and the codebase audit:

### Language Ergonomics (Zero Magic, Pure Mo Feel)
- **`x = opt or return Error(...)` / `or break` / `or continue` (#3):** Early-return control-flow expression on `Option`/`Result` unwrapping (`res = db.query(...) or return Error(...)`), eliminating nested `case` pyramids (`arvo-starter/routes.mo` had 30 manual `.map_error` / `case` adapters).
- **`var` type annotations (`#4`):** `var xs: List(Int) = []` directly on mutable bindings.
- **`E0068` variant catch-all & field elision:** `_` arm + `Foo(..)` ignoring fields on sum types when the tag is what matters.
- **Functional record update (`user with { role: Admin }`):** Clean immutable record updates on large state structs.
- **`E1150` top-level constant read (`#9`):** Allow top-level constant bindings/lists to read pure module-level constants inside deferred functions cleanly.
- **Struct field vs UFCS disambiguation (`#14`):** Allow `rec.method(...)` call syntax even when a field has a colliding name (or provide clear disambiguation).
- **Multi-char / descriptive generic parameters + traits / abilities roadmap (`#11`):** Lift restrictive single-letter / alphabetical type-parameter rules (`Item`, `Key`, `Val`) and prepare user-defined abilities for `MoDB.Row` / `Arvo.Handler` / `Inspect`.
- **`Bytes` `Json` derivation (`#12`)** and clearer scoped capability closures (`Sqlite.transaction`, `Display.run_app`, background tasks without passing manual `ctx: C` everywhere).

### Standard Library & HTTP/`api` High-Leverage Additions
- **`BytesBuilder` write-side packing (`#5`) + LE/`f32`/`f64` + `Bytes.find`:** Essential for `MoDB` B+Tree pages, PNG/WebP encoding in `MoBrowse`, and binary wire protocols without intermediate `List(Byte)` allocations.
- **Bitwise integer ops (`&`, `|`, `^`, `<<`, `>>`, unsigned `ushr`):** Needed for hash functions (notably fixes the current non-XOR FNV-1a ETag approximation in [`lib/api.mo`](../../lib/api.mo)), quantized vectors in `MoDB`, PNG/Brotli codecs in `MoBrowse`, and crypto primitives.
- **Full `Float` math:** `sin`, `cos`, `tan`, `asin`, `acos`, `atan2`, `exp`, `ln`, `log10`, `pow`, `sqrt`, `floor`, `ceil`, `round`, `is_nan`, `is_infinite` — unblocking `MoDB` vector cosine/L2 similarity & `MoBrowse` SVG/Canvas geometry.
- **Rich `Text` primitives:** `split_once`, `rsplit_once`, `find`, `rfind`, `slice`, `strip_prefix`, `strip_suffix`, `trim_start`, `trim_end`, fast ASCII case-folding — eliminating quadratic char-list scanning in parsers.
- **Batteries-included stdlib modules:** `Url` (query/path builder & percent codec), `Csv`, `Regex` (linear-time NFA/DFA, zero ReDoS), `CliArgs` (typed flag/subcommand parser replacing repetitive hand-written `Args.get` boilerplate), `Sqlite.exec_batch`.
- **Production `api` & WebSocket/Stream features:** `on_start` / shutdown hooks, typed route middleware (`use auth`, rate limit, logging, CORS presets), first-class streaming request/response bodies (beyond the header-smuggled SSE relay hook), native WebSockets (`ws "/stream" on handler`) for `Mosh`/`Arvo`/`Motet`, optional native `rustls` TLS listener (`--tls-cert`/`--tls-key`).
- **Interactive terminal & subprocess capabilities:** `Console.write` (no trailing newline), `flush`, `read_bytes`, `isatty?`, `terminal_size`, raw mode for TUI apps; `Command.spawn` with piped `stdin`, interactive PTY mode, and explicit allowlisted env propagation (critical for `Mosh`).
- **Structured Concurrency (`Task.all` / `Task.race` / cancellation tokens):** Bounded parallel fan-out inside `api` / CLI programs (`Motet` parallel LLM tool execution, `MoBrowse` parallel subresource fetches, `Danaflow` DAG stages).
- **Platform & Test Runner Parity:** macOS Seatbelt + Windows Job-Object confinement matching Linux Landlock/Seccomp; parallel multi-core `mo test --jobs N`; code coverage (`mo test --coverage`); compiler lowering cache / `E1152` headroom.

---

## 5. Ecosystem Multiplier Matrix

How every phase directly upgrades the entire Mo ecosystem:

| Project | Phase 1A (Immediate) | Phase 1B (Ergonomics & Limits) | Phase 2 (Magic Capabilities) | Phase 3 & 4 (LSP, Packages, Native Speed) |
| --- | --- | --- | --- | --- |
| **MoDB** | Lock-free `HeapBudget` + fast VM stack slashes 100k query/index overhead; pooled SQLite + poll loop cuts `ShopApi` p50 below 1–2 ms; `List.group_by` stops silent $O(N^2)$; multi-worker live `actor`s stay stateful under load. | `BytesBuilder` write packing, bitwise ops, `Float` math (vector cosine/L2), `or return`, `E1150` fix, higher lowering headroom. | **Delete custom `enum Disk` simulator**: native `Files.in_memory` crash/tear chaos testing; `.motrace` -> `test` for storage corruptions; Moldable B+Tree page/ledger/world inspector. | Cranelift native AOT/JIT closes the remaining gap with C SQLite; Perceus `in_place` contracts protect CoW page updates; `mo.toml` pure-dep guarantees. |
| **Arvo** | Stateful multi-worker `actor`s + actors in scheduled `job`s; zero 20 ms latency floor; keep-alive concurrency; pooled SQLite per worker with auto-rollback. | Raises `E1152` limit blocking `MoDB + Auth + MoBrowse` bundles; `or return` cuts 30+ `.map_error` boilerplate wrappers in starter routes; `Sqlite.exec_batch`, `Text.split_once`, `Url`. | `--admin-socket` + `/__mo` route/DB/actor telemetry & `mo push` hot reload; `durable actor`s for background workflows; prod `.motrace` -> zero-I/O regression tests. | `mo lsp` + `mo mcp` inside Arvo Studio; `mo emit --target=wasm` shares validation & `Decimal` logic directly with `@arvo/react`; `mo build` single-binary deploys. |
| **MoBrowse** | Fast VM call/ALU dispatch + lock-free `HeapBudget` speeds HTML/CSS/JS/PNG loops dramatically; VS Code highlights `Display` code cleanly. | Bitwise ops + LE/`f32`/`f64` bytes + `Float` math + `Text` helpers accelerate image/Brotli decoders and SVG/layout geometry; raised lowering ceiling for combined Arvo packages. | `Display --inspect-socket` inspects DOM/layout hit-boxes live; Moldable DOM/style inspector; `.motrace` captures flake-free browser rendering bugs. | Retained `ImageId` GPU textures + `font_family` measurement + GPU `wgpu` backend unlock smooth 60–120 FPS browsing; Powerbox file picker lets users open local HTML/PDFs safely. |
| **Mosh** | Real multi-worker `actor`s + zero keep-alive starvation for concurrent tool sessions & SSE streams; randomized SipHash resists untrusted map keys. | `or return`, `CliArgs`, `Regex`, interactive `Console` + piped `stdin`/PTY `Command`. | **Flight-recorded agent turns (`.motrace`) + `mo replay --to-test` + 6-tool `mo rewind` MCP** give Mosh bit-exact time-travel debugging! | Native `mo lsp` + `mo mcp` built into `mo` replaces ad-hoc shell checks with millisecond symbol/type/fix/test tools; macOS Seatbelt child confinement. |
| **Motet** | Persistent live `actor`s across HTTP workers & `job`s enable multi-agent in-process rosters without external DB round-trips per message. | Native WebSockets, `api` middleware, streaming responses, `Url`. | `durable actor`s persist agent memory across restarts & `mo push` live upgrades without dropping active SSE/WS clients. | `Task.all`/`Task.race` fans out parallel LLM tool calls; capability-locked `mo.toml` isolates untrusted agent plugins (`allow = []` or read-only). |
| **Vellum** | Pooled SQLite + zero keep-alive starvation + `List.group_by` fix keep document trees & collaboration responsive; persistent actors track live presence. | `or return`, `Text`/`Json` helpers, WebSockets, `Sqlite.exec_batch`. | Moldable document/diff inspector + `.motrace` sync reproducers + `mo test --chaos` for offline sync merges. | GPU `Display` + retained images + IME/menus/AccessKit for rich native editor; Powerbox open/save dialogs (`Files.File`) with full P8 sandbox safety. |
| **Danaflow** | Sub-ms HTTP dispatch + fast VM execution + stateful actor schedulers (`job` + `actor` now work together). | `Command` piped `stdin`/env allowlists, `Csv`/`Url`/`CliArgs`, parallel `mo test`. | Chaos fault-injection for polyglot pipeline steps; `--admin-socket` & `durable actor` pipeline state; `.motrace` failed-DAG step replay. | `Task.all`/`Task.race` DAG concurrency; `mo build` single binary + `mo.lock` supply-chain guarantees for pipeline plugins. |

---

## 6. Phased Execution Roadmap & Exit Criteria

Work proceeds in four disciplined phases, keeping Lean Core proofs, Rust CI gates (`ci/check.sh`), and documentation in sync at every boundary.

### Phase 1A — Pillar 1 Critical Fixes & Immediate Speed (Active Baseline)
- **Scope:**
  - Persistent thread-safe `SharedActorRuntime` for `api` + `job_worker_main`, restoring full multi-worker concurrency (`ApiGeneration`, `crates/mo-vm/src/simulation.rs`, `crates/mo-service/src/api_server.rs`).
  - OS `rustix::event::poll` accept + non-blocking idle HTTP/1.1 keep-alive parking (`MO_LIMIT_API_KEEPALIVE_CONNS`) eliminating the 20 ms accept sleep and 8-connection worker starvation.
  - Per-worker P8-verified `SqlitePool` with automatic uncommitted-transaction `ROLLBACK` (`crates/mo-host/src/sqlite.rs`, `crates/mo-service/src/api_server.rs`).
  - Lock-free atomic `HeapBudget` with per-node `Rc<HeapBudget>` + process-wide CSPRNG SipHash key (`crates/mo-heap/src/lib.rs`).
  - Flat contiguous `VmStack`, in-place `TailCall` frame reuse, reusable call/prim/host/sim arg scratch buffers, and direct zero-clone scalar dispatch (`crates/mo-vm/src/lib.rs`).
  - $O(N)$ `List.group_by` (`lib/list.mo`), `mo diff` single-file Git `HEAD` `mo.toml` fix (`crates/mo-upgrade/src/diff.rs`), and VS Code grammar sync (`editors/vscode/syntaxes/mo.tmLanguage.json`).
- **Exit Criteria:** All new unit/integration tests pass (actor persistence + multi-worker + job actors, keep-alive non-starvation, pooled SQLite rollback recovery, `mo diff` `mo.toml`, $O(N)$ `group_by`), loopback HTTP p50 drops from 20 ms+ to sub-millisecond/low-single-digit ms, and `bash ci/check.sh rust` + targeted drivers pass cleanly.

### Phase 1B — High-Leverage Ecosystem Ergonomics & Compiler Headroom
- **Scope:**
  - Raise / shard lowering budget (`E1152`) & lay module-caching groundwork so large `Arvo + MoDB + MoBrowse` bundles compile comfortably.
  - Stdlib & primitives (updating `prims.def`, `docs/design/library.md`, `formal/` Lean tables together): `Map.take`, `BytesBuilder` write-side packing (LE/BE + `f32`/`f64`) + `Bytes.find`, bitwise integer ops (`&`, `|`, `^`, `<<`, `>>` + real XOR FNV-1a ETag in `lib/api.mo`), full `Float` math, `Text` slicing/splitting helpers, `Sqlite.exec_batch`.
  - Language ergonomics: `x = opt or return Error(...)`, `var x: T = ...`, `E0068` variant catch-all / `..`, `E1150` top-level constant read inside deferred functions, functional record update.
  - Parallel `mo test --jobs N`, `tree-sitter-mo` CLI grammar regeneration + Zed query sync.
- **Exit Criteria:** `MoDB` deletes write-packing & bit-twiddling workarounds (`FRICTION.md` #3/#4/#5/#9 resolved), `Arvo + MoDB + MoBrowse` compiles cleanly well under lowering budget, and Lean differential checks remain 100% green.

### Phase 2 — The Category-Defining Triad (Magic Layer)
- **Scope:**
  - **Universal Flight Recorder (`.motrace`) + `mo replay --to-test` + `mo rewind` + 6-tool Time-Travel MCP.**
  - **First-Class Chaos Simulation (`mo test --chaos`)** across `Files.in_memory` crash/page-tearing, `Network.fake`, `Sqlite.fake`, and `ApiTest` concurrency interleaving with minimal shrinking.
  - **Unified Living Control Plane:** `--admin-socket` + `/__mo` inspector on `api` servers, `durable actor`s with SQLite WAL/snapshot recovery, `Display --inspect-socket`, and Moldable custom `Inspect` projections.
- **Exit Criteria:** Any failing HTTP request or `Display` crash produces a `.motrace` that `mo replay --to-test` converts to a passing offline `test "..."` regression suite; `MoDB` crash invariants run cleanly under `mo test --chaos`.

### Phase 3 — Daily-Driver Dominance (IDE, Packages, Production `api`, Desktop `Display`, Platform)
- **Scope:**
  - Incremental content-addressed compiler + `mo lsp` (with inline live `examples` evaluation & `mo fix` code actions) + `mo mcp --stdio`.
  - Capability-locked package manager (`mo.toml` Git/versioned deps + `mo.lock` + `allow = [...]` ceilings enforced across transitive deps + `mo deps vendor`).
  - Powerbox OS file dialogs (`pick_open_file` -> `Files.File`, `pick_folder` -> `Files`), non-blocking native OS dialogs, retained `ImageId` textures, `font_family` measurement, IME, menus, AccessKit, and GPU (`wgpu`/Vello) backend in `crates/mo-gui/`.
  - Production `api` WebSockets, first-class streams, route middleware, `on_start` hooks, optional TLS; interactive `Console` & piped-`stdin`/PTY `Command`; macOS Seatbelt & Windows Job-Object parity.
- **Exit Criteria:** Zero external wrapper tooling needed for `Arvo`, `MoBrowse`, `Mosh`, `Vellum`, or `Danaflow`; third-party pure packages verified capability-free at compile time.
- **Built so far:** `mo mcp` (eight compiler tools for agents) and `mo lsp` (diagnostics from unsaved text, a file's `examples` run as it is edited, hover, definition, references, formatting and compiler quick fixes); `allow = [...]` capability ceilings on `mo.toml` dependencies (E1111); git dependencies, `mo.lock` and `mo deps`, which vendors into `.mo/deps` (there is no separate `mo deps vendor`); and `job "name" handler every start` in an `api` block, which runs before the server answers a request at each start and reload; `wrap handler` route middleware for an `api` block or a `scope`; `mo serve --tls-cert FILE --tls-key FILE`, which serves an `api` over HTTPS; and WebSockets, which a `get` route accepts with `Api.websocket(topics, to)` and which run one `post` route for each message.
- **Not built:** the incremental compiler (a whole-program check of the largest Arvo starter takes about 0.1 s, so `mo lsp` and `mo mcp` check the whole program on each request); starting `mo lsp` from the VS Code and Zed extensions; binary WebSocket messages; streaming request and response bodies (server-sent events already stream through `Api.sse_stream` and `Api.sse_relay_stream`); and every `Display`, `Console`, `Command` and platform-parity item above.

### Phase 4 — Native Speed, Formal Proofs & Everywhere Deployment
- **Scope:**
  - Cranelift JIT/AOT compilation backend over verified `MOBC` bytecode (preserving 100% Perceus/limit/defect semantics) + true self-contained native `mo build`.
  - Branch-guided + SMT `promise` verification (`mo check --prove`) and Perceus `mo check --reuse` + opt-in `in_place` contracts + `mo diff` reuse checks.
  - Structured concurrency (`Task.all`, `Task.race`) and `mo emit --target=wasm` for sharing pure Mo business logic with browser frontends.
- **Exit Criteria:** `MoDB` compute-bound benchmarks match C/Rust-class latency within ~2× while preserving full Mo safety; `mo check --prove` proves core algebraic `promise` contracts statically; `mo build` ships a zero-dependency native executable.
