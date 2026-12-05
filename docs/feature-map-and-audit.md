# Mo v0.9.5 — Code-Verified Feature Map & First-Principles Audit

> **Baseline audited:** `main` at `1ac47917` (Dec 4, 2026) — stamped `v0.9.5` in [`version.def`](../crates/mo-def/defs/version.def).
> **Rule applied:** Code is truth. Every count, capability, runtime behavior, and gap below was verified directly in the Rust crates, `.def` tables, `lib/`, `packages/arvo/`, and benchmark outputs—not taken on faith from READMEs or AI-authored roadmaps.

---

## 1. Executive Snapshot: Where Mo Actually Stands Today

Mo is no longer an early prototype—it is a **244,915-line pure safe Rust** compiler, verifier, VM, test engine, and server runtime across **18 crates** ([`Cargo.toml`](../Cargo.toml)) with `#![forbid(unsafe_code)]`, zero OpenSSL, and zero system `libsqlite3`.

It is also suffering from **severe velocity whiplash**. Look at how fast the project grew out from under you:

```mermaid
flowchart LR
    E1["Era 1: Oct 12 - Nov 18\nCore Language + Services (C17)\nLean 4, Bison, Perceus, TLA+,\nPromises, Upgrades (v0.1-v0.3)"] --> E2["Era 2: Nov 19 - Dec 1\nPure Rust Rewrite + App Sprint\nArvo, MoDB, Motet, Mosh,\nVellum, Mobrowse (v0.3-v0.6.1)"]
    E2 --> E3["Era 3: Dec 3 - Dec 4 (48 hrs!)\n28 AI PRs (#447-#474)\nAbilities, Task, 15+ stdlib mods,\nmo build, RRB/HAMT, Seatbelt (v0.9.5)"]
    E3 --> E4["Today: Dec 5\nPause, Ground & Re-Own\nSeparate Crown Jewels from\nShallow Bolt-Ons"]
```

### The Hard Numbers (Verified in Code)

| Surface | Actual Count Today | Source of Truth |
| --- | ---: | --- |
| Rust workspace | **18 crates / 244,915 LOC** | [`Cargo.toml`](../Cargo.toml) |
| Embedded stdlib modules | **40 modules** (`lib/*.mo`) | [`lib/`](../lib) |
| External first-party package | **1 package / 12 modules** (`arvo`) | [`packages/arvo/mo.toml`](../packages/arvo/mo.toml) |
| Embedded runtime modules | **14 modules** (HTTP/MCP protocol) | [`runtime/`](../runtime) |
| Built-in primitives | **258** (22 are `*_raw` shortcuts) | [`prims.def`](../crates/mo-def/defs/prims.def) |
| Capability hostops | **126** (37 are `*_raw` shortcuts) | [`hostops.def`](../crates/mo-def/defs/hostops.def) |
| VM bytecode opcodes | **87** (`MOBC` v0.4) | [`opcodes.def`](../crates/mo-def/defs/opcodes.def) |
| Built-in capabilities | **19** capability type names | [`types.rs`](../crates/mo-check/src/types.rs#L10-L31) |
| CLI subcommands | **22** (+ `--version` / `--help`) | [`cli.rs`](../crates/mo-cli/src/cli.rs#L17-L43) |
| MCP compiler tools | **14** tools (`mo mcp`) | [`mcp_cmd.rs`](../crates/mo-cli/src/mcp_cmd.rs) |
| In-repo programs | **13 examples + Arvo starter, 10 CLI tools, 6 services** | [`examples/`](../examples/README.md), [`tools/`](../tools/README.md), [`services/`](../services/README.md) |

### Where the Weight Lives (Top Crates by Rust LOC)

| Crate | Total LOC | Src LOC | What it does |
| --- | ---: | ---: | --- |
| `crates/mo-check` | 41,290 | 38,561 | Modules, packages, types, abilities, `api`/`actor` checker, ceilings |
| `crates/mo-service` | **30,310** | **29,767** | HTTP/TLS/WS/SSE/MCP server, hot-reload, durable SQLite actors, upgrades |
| `crates/mo-cli` | 26,254 | 13,036 | 22 CLI subcommands, `mo build`, `mo lsp`, `mo mcp`, `mo doc`, `mo install` |
| `crates/mo-host` | 21,582 | 20,212 | Real & fake capabilities, OS confinement (Landlock/seccomp/Seatbelt), traces |
| `crates/mo-lower` | 16,546 | 15,642 | Desugaring, monomorphization, `api`/`actor`/ability lowering to Mo Core |
| `crates/mo-prim` | 15,595 | 15,303 | Built-in primitives (8,885 LOC is Unicode 16 tables) |
| `crates/mo-test` | 14,731 | 13,707 | Examples, promises, shrinking, chaos, mutants, coverage |
| `crates/mo-vm` | 10,367 | 8,890 | Pre-decoded register VM, actor simulation, `Task` parallel runner, rewind |
| `crates/mo-gui` | **4,916** | **4,916** | 2D software renderer (`tiny-skia` + `cosmic-text`) + optional `winit` windowing |

> [!WARNING]
> **Notice two glaring facts in that table:**
> 1. `crates/mo-service` (30.3k LOC, with [`api_server.rs`](../crates/mo-service/src/api_server.rs) alone at **4,983 lines**) is almost as large as the entire typechecker.
> 2. `crates/mo-gui` (4.9k LOC) is **still unconditionally linked** into default `mo` builds via [`mo-host/Cargo.toml`](../crates/mo-host/Cargo.toml), despite the roadmap claiming it is quarantined.

---

## 2. Reality Check vs. Your Vision (No Marketing Spin)

Your real goal for Mo is crystal clear: **an AI-authored, human-verified default language replacing the Rust-vs-Go dilemma (with Ruby/Elixir calm syntax, Go-like stdlib & fast iteration, single-binary deploy, and BEAM-like actors/isolation/hot-reload) for Web APIs & full-stack web apps, CLIs/internal tools, and living services—not low-level systems/kernel work.**

Here is the unvarnished truth on how `v0.9.5` measures up to each pillar right now:

| Your Goal | Reality in `v0.9.5` Code | Honest Grade |
| --- | --- | --- |
| **AI-first authoring + human verification** | **Genuinely extraordinary.** `examples`, non-vacuous `promise`, `mo diff` (authority/wire/contract diffs), deterministic fakes, `mo fix`, structured `--json` errors, zero warnings, `mo mcp`, and `.motrace` time-travel replay are world-class. | **A+** |
| **Calm Ruby/Elixir syntax + Rust safety without borrow checker** | **Very strong.** Clean `end`-delimited blocks, ADTs (`struct`/`enum`), exhaustive `case`, `Option`/`Result` + `try`, exact `Decimal`, Perceus value semantics, no `null`, no exceptions. | **A** |
| **Security by construction (zero ambient authority)** | **Very strong core.** Capabilities passed explicitly, narrowed monotonically (`within`, `read_only`, `allow_hosts`, `allow_programs`), enforced per-dependency in `mo.toml` (`allow = [...]`), backed by Linux Landlock/seccomp and macOS Seatbelt. | **A** |
| **Fast compile & test loops + single-binary deploy** | **Good ergonomics, misunderstood packaging.** `mo check` / `mo test` are fast with no `target/` disk bloat. `mo build` gives a single executable with **2.7 ms cold start**—*however*, it is a **bytecode-trailer self-bundler** (copies the `mo` interpreter + appends `.bc`), **not** a native machine-code compiler. | **B+** |
| **Go-like stdlib** | **Broad on paper (40 modules), uneven in depth.** Great fundamentals (`Json`, `Sqlite`, `Http`, `Date`, `Crypto`), plus a 48-hour sprint of 15+ newer modules (`Regex`, `Compress`, `Tz`, `Toml`, `Csv`, `Url`, `Cli`, `Websocket`, `Task`) with lots of `*_raw` stringly-typed seams. | **B-** |
| **Runtime execution speed** | **Fast startup, slow compute.** See benchmark table below: `mo build` cold-starts 4x faster than Python, *but* `list-building` is **3x slower than Python** and `map-updates` is **5.5x slower than Python** (50x slower than Rust). | **C** |
| **BEAM actors & hot reload** | **Different physics than BEAM.** Mo's `actor`/`durable actor` are **compile-time singletons** (max 1 per module) whose handlers are **pure functions** (no I/O, no dynamic spawn, no actor-to-actor calls inside handlers). In exchange, you get SQLite replay logs, machine-checked `promise` invariants, and live typed `mo push` upgrades. `api` `--watch` does quiescent reload in dev. | **B-** (great for what it is, *not* BEAM!) |
| **FastAPI / Rails web experience** | **Ambitious and working, but architecturally top-heavy.** Declarative `api ... end` + OpenAPI 3.1 + `ApiTest.send` is genuinely cool (very FastAPI-like). `packages/arvo/` is a solid Rails/Inertia start. **But** `mo-service` hardcodes huge web/proxy features (SSE relay, WS hub, static server, `/__mo` inspector, jobs) directly in Rust. | **B-** |

### Real Benchmark Numbers ([`results-v0.9.5.json`](../bench/performance/results-v0.9.5.json))

| Workload | `mo build` | `mo run` | Python 3 | Node.js | Rust |
| --- | ---: | ---: | ---: | ---: | ---: |
| `cold-start` | **2.70 ms** (6.9 MB) | 50.29 ms | 10.72 ms | 24.38 ms | 1.54 ms |
| `text-processing` | **22.42 ms** (8.8 MB) | 68.43 ms | 16.79 ms | 39.66 ms | 2.21 ms |
| `list-building` | **71.70 ms** (10.0 MB) | 120.80 ms | 24.16 ms | 36.76 ms | 2.07 ms |
| `map-updates` | **127.66 ms** (7.2 MB) | 176.81 ms | 23.22 ms | 31.16 ms | 2.52 ms |

> [!IMPORTANT]
> For CLIs, scripts, and I/O-bound web APIs (SQLite/HTTP), a **2.7 ms cold start** and **~10 MB RSS** is genuinely awesome—you beat Python and Node on startup and memory by miles. Just know honestly that **Mo's VM is currently slower than Python on CPU/collection-heavy loops**, because Cranelift native compilation was dropped from Phase 4 and the new persistent RRB/HAMT trees optimize shared snapshots at some single-owner mutation cost.

---

## 3. Complete Mo v0.9.5 Feature Map (Layer by Layer)

### Layer 1: Core Language & Type System

- **Syntax & Grammar** ([`lexer.rs`](../crates/mo-syntax/src/lexer.rs), [`ast.rs`](../crates/mo-syntax/src/ast.rs), [`mo.y`](../grammar/mo.y)):
  - 37 keywords (`module`, `expose`, `use`, `fn`, `struct`, `enum`, `var`, `if`/`else`, `case`, `for`/`in`, `while`, `break`, `continue`, `return`, `try`, `and`/`or`/`not`/`is`/`implies`, `true`/`false`, `stop`, `promise`, `allows`/`forbids`, `examples`, `test`, `assert`, `where`, `with`, `end`, `service` [retired], `api`, `actor`), plus contextual clauses (`ability`, `durable`, `calls`, `as`).
  - Proven unambiguous LR(1) grammar verified by Bison (zero shift/reduce conflicts).
  - Immutable bindings by default (`x = 1`), explicit local mutation (`var x = 1`, `+=`, `-=`), record updates (`x with field: val`), dot-call UFCS (`xs.map(...)`), string interpolation (`"hi #{name}"`), scientific floats, byte literals, dynamic `stop expr`, and `else:` catch-all arms in `case`.
- **Types** ([`types.rs`](../crates/mo-check/src/types.rs)):
  - Primitives: `Bool`, `Int` (checked 64-bit, overflow stops), `BigInt`, `Byte`, `Decimal` (exact 128-bit financial math), `Float`, `Char`, `Text` (UTF-8), `Bytes`, `Unit`, `Range`, `Time`, `Duration` (`5.seconds`, `1.minute`, `100.milliseconds`, `50.microseconds`).
  - Collections & containers: `List(T)`, `Map(K, V)` (insertion-ordered), `Set(T)`, tuples `(A, B)`, `Option(T)` (`Some`/`None`), `Result(T, E)` (`Ok`/`Error`), `Ordering`.
  - User types: `struct` (with optional `as "wire_name"` and omit-`None` JSON mapping), `enum` (tagged unions), opaque types (`expose Account` vs `expose Account(..)`).
- **Generics & Abilities** ([`abilities.rs`](../crates/mo-check/src/abilities.rs)):
  - Multi-char declaration-order type params (`fn index_by[Key, Val](...) where Key: Equal + Hash`).
  - **6 compiler-derived built-in abilities:** `Equal`, `Hash`, `Order`, `Text`, `Number`, `Json` (auto-derived for structs/enums, customizable via `compare`, `to_text`, `to_json`, `from_json`).
  - **Static user-defined `ability` blocks** (added in `#452`): declare method signatures on `Self`, monomorphized statically at compile time.
  - Scoped capability closures (added in `#452`) and `Result(Int, E)` return from `main`.
- **Modules & Packages** ([`packages.rs`](../crates/mo-check/src/packages.rs), [`ceilings.rs`](../crates/mo-check/src/ceilings.rs)):
  - Explicit `module`, `expose`, `use` with `use X as Y` aliases and package-scoped namespaces.
  - `mo.toml` + `mo.lock` supporting local path deps and Git deps (SemVer MVS + `subdir`) fetched into `.mo/deps` via `mo deps`.
  - **Per-dependency capability ceilings (`allow = [...]`)**: the compiler refuses any dependency that uses a capability you didn't explicitly grant it in `mo.toml`.

### Layer 2: Verification & Human-Trust Superpowers (Mo's Crown Jewels)

- **Co-located specs inside functions:**
  - `examples ... end`: concrete input/output assertions checked right beside the function.
  - `promise ... end`: property-based invariants tested with deterministic input generation, automatic shrinking, and **automatic non-vacuity checking** (prevents `false implies anything` tautologies!).
  - `test "name" ... end`: unit & integration tests with zero-I/O fakes.
- **Test engine modes** (`mo test`, [`crates/mo-test`](../crates/mo-test/src/lib.rs)):
  - Parallel test execution (`--jobs`), targeted filters (`--only`, `--in`).
  - Automatic actor crash-recovery & actor-promise checking (`Module.service.recovery`).
  - `--chaos` / `--seed` / `--chaos-runs`: deterministic fault injection across `Files.crash`, `Clock.with_jitter`, `Network.with_chaos`, `Sqlite.with_chaos`, and `Task` scheduling.
  - `--mutants`: opt-in mutation testing to prove your specs actually catch broken implementations.
  - `--coverage` / `--lcov`: line, branch, and promise coverage reporting.
- **Behavioral & Authority Diffing (`mo diff`, [`diff.rs`](../crates/mo-upgrade/src/diff.rs)):**
  - Compares two revisions and reports **capability/authority changes, wire/JSON/HTTP schema changes, durable state schema changes, and contract/promise changes**—built specifically for your "humans only review mission-critical PRs" workflow.
- **Flight Recorder & Time-Travel Debugging ([`trace.rs`](../crates/mo-host/src/trace.rs), [`rewind.rs`](../crates/mo-upgrade/src/rewind.rs)):**
  - `mo run --record FILE.motrace` / `mo serve --record`: records every host capability interaction (mode `0600`, secrets redacted).
  - `mo replay --to-test`: converts a recorded trace into a standalone regression test.
  - `mo rewind FILE.motrace`: step forward/backward (`--step`, `--back`, `--watch-var`, `--inspect`) using periodic VM checkpoints, even exposed over MCP (`--mcp`).

### Layer 3: Object-Capabilities & OS Confinement

All **19 built-in capability types** ([`types.rs`](../crates/mo-check/src/types.rs#L10-L31)) and **126 hostops** ([`hostops.def`](../crates/mo-def/defs/hostops.def)):

| Capability | Operations | Narrowing / Sandbox | Deterministic Test Fake |
| --- | --- | --- | --- |
| `Args`, `Env` | Read CLI args, env lookup & `to_map` | Explicit grant to `main` | `Args.of`, `Env.of` |
| `Console` | `print`, `error`, `write`, `read_line`, binary `read_bytes`/`write_bytes`, `isatty?`, `flush` | Explicit grant | `Console.fake`, `fake_input`, `fake_bytes`, `printed`, `written_bytes` |
| `Files`, `ReadFiles`, `Files.File` | Text/bytes read/write/append/rename/remove/mkdir/list/entries/walk/stat/temp_folder + **random-access binary `open`/`read_at`/`write_at`/`size`/`truncate`/`sync` + shared/exclusive file locks** | `within(sub)`, `read_only()`, `openat2` `RESOLVE_BENEATH` containment | `Files.in_memory`, `in_memory_bytes`, `Files.crash` |
| `Clock` | `now`, `sleep`, `monotonic` | Explicit grant | `Clock.fixed`, `Clock.with_jitter` |
| `Random`, `SecureRandom` | PRNG ints, CSPRNG bytes (`getrandom`) | Explicit grant | `Random.seeded`, `SecureRandom.seeded` |
| `Network`, `Connection` | TCP `connect`, TLS 1.2+ `connect_secure` (`rustls`), Unix sockets `connect_unix`, timeouts, connection recycling, raw WS framing | `allow_hosts([...])`, `mo.toml` ceilings | `Network.fake`, `fake_scripted`, `recorded_calls`, `with_chaos` |
| `Sqlite`, `Sqlite.Database` | `open`, `run`, `query`, `execute`, `exec_batch`, `transaction`, typed `decode[T]` | WAL mode, SQLite authorizer guards, `--state-dir` isolation | `Sqlite.fake`, `:memory:`, `stats`, `with_chaos` |
| `Command`, `Command.Process` | Shell-free `run`, `spawn`, stdin write/close, `poll_output`, `kill`, `wait`, `pid`, `alive?` | `within`, `allow_programs`, `allow_loopback`, `allow_workspace_paths`, **Linux Landlock + seccomp**, **macOS Seatbelt** (no Windows sandbox yet) | `Command.fake` |
| `Display`, `Display.Window` | Window open, binary draw-command stream, event polling, text measurement, PNG render, clipboard, file dialogs, menus, font loading | *Half-quarantined* (`winit` gated, `tiny-skia`/`cosmic-text` still always linked!) | `Display.fake`, `fake_dialogs` |
| `ApiTest.App` / `Simulation` | In-memory API testing (`ApiTest.send`, `mcp_call`). **`Simulation` is retired/vestigial** in `CAPABILITY_NAMES`. | Test-only | N/A |

### Layer 4: Standard Library (All 40 Modules in `lib/`)

| Category | Modules | Depth / Implementation Reality |
| --- | --- | --- |
| **Core types & collections** | `List`, `Map`, `Set`, `Option`, `Result`, `Text`, `Bytes`, `BytesBuilder`, `BigInt`, `Float`, `Unicode16`, `BTreeMap`, `PriorityQueue` | **Solid.** Core ops backed by Rust prims + persistent RRB/HAMT (`BTreeMap` & `PriorityQueue` are pure Mo). `Bytes` has 39 prims including full BE/LE int/float packing. |
| **Time & Dates** | `Time`, `Duration`, `Date`, `Tz` | **Good.** `Date` is pure Mo (495 lines); `Tz` wraps `jiff-tzdb` via 2 `*_raw` prims. |
| **Data formats & CLI** | `Json` (1,264 lines), `Toml` (598 lines), `Csv`, `Ndjson`, `Base64`, `Url` (426 lines), `Path`, `Cli`, `Uuid`, `Inspect` | **Mixed.** `Json` is battle-tested with native Rust parser + compiler-derived ability. `Toml`/`Csv`/`Ndjson`/`Url`/`Path`/`Cli`/`Uuid` are brand-new pure-Mo modules shipped Dec 3 (`#456`). |
| **Crypto, Regex & Compression** | `Crypto` (437 lines), `Regex` (74 lines), `Compress` (323 lines) | **Capable but `*_raw`-heavy.** `Crypto`: SHA-256/512, BLAKE3, HMAC-SHA1/256/512, AES-GCM `seal`/`open`, scrypt passwords, Ed25519/P-256/RS256. `Regex`: `regex-lite` (cached). `Compress`: gzip/deflate/zstd + pure-Mo `tar`. Heavy `*_raw` string-error wrappers. |
| **I/O & Databases** | `Files`, `ReadFiles`, `FileError`, `Sqlite` (721 lines), `Command` (364 lines) | **Strong.** `Sqlite` has typed struct decoding (`Sqlite.decode[T]`) & transactions; `Command` is rich and confined. |
| **Web & Networking** | `Network`, `Http` (1,953 lines), `Websocket` (208 lines), `Api` (1,926 lines) | **Large & complex.** `Http` supports streaming & SSE client parsing. `Websocket` client uses raw hostops on `Connection`. `Api` holds request/response, routing helpers, SSE/WS/Job `Effect`s, static serving, and MCP helpers. |
| **Concurrency** | `Task` (43 lines) | **Shallow hook.** Sequential Mo fallback intercepted by string/filename match (`"Task."` + `task.mo`) in [`mo-vm/src/task.rs`](../crates/mo-vm/src/task.rs) to fork OS threads. |
| **Desktop GUI** | `Display` (1,132 lines) | **Out-of-scope baggage.** Serializes 2D draw commands into raw `Bytes` for `mo-gui`. |

### Layer 5: Web, APIs & Full-Stack (`api ... end` + `packages/arvo/`)

- **Declarative `api ... end` blocks** ([`apis.rs`](../crates/mo-check/src/apis.rs), [`api_server.rs`](../crates/mo-service/src/api_server.rs)):
  - Clauses: `port`, `cors`, `sqlite name from "path"`, `actor name: ActorType`, `auth Principal via handler` (supports required `Principal` and optional `Option(Principal)`), `wrap middleware`, nested `scope "/prefix" ... end`, `static "/prefix" from "dir"` (ETag/304, MIME, `nosniff`), `get`/`post`/`put`/`patch`/`delete "/path/:id" handler`, `job name handler`, `mcp "/path" ... end` (Streamable HTTP MCP `"2025-06-18"`), and exhaustive `status ErrorCase = 404` mappings.
  - Runtime features in `mo serve`: multi-worker HTTP/1.1 & HTTPS (`--tls-cert`/`--tls-key`), automatic `/openapi.json` + interactive `/docs`, WebSockets + [`ws_hub.rs`](../crates/mo-service/src/ws_hub.rs) (1,003 lines), [`sse_broker.rs`](../crates/mo-service/src/sse_broker.rs), outbound HTTP-to-SSE [`sse_relay.rs`](../crates/mo-service/src/sse_relay.rs), `Api.Effect` (`SsePublish`, `SseRelay`, `SpawnJob`, WS), `--watch` quiescent hot-reload, `/__mo` loopback-only HTML live inspector (`--inspector`).
  - Testing: zero-socket `ApiTest.send` and `ApiTest.mcp_call`.
- **Arvo Web Framework** ([`packages/arvo/`](../packages/arvo/mo.toml), extracted out of `lib/` in `#451`):
  - 12 pure-Mo modules: `Cookie`, `Session` (AES-256-GCM + SQLite), `Csrf`, `Flash`, `Form` (urlencoded + multipart uploads), `Inertia` (v2 + Vite manifest + React 19 starter in [`examples/arvo-starter`](../examples/arvo-starter/README.md)), `Changeset` (validation), `Migrations`, `Audit` (ULIDs + optimistic locking), `Auth`, `Jobs` (SQLite-backed durable job queue), `WebTest` (cookie-jar/CSRF/Inertia test client).

### Layer 6: Actors, Persistence & Living Operations

- **`actor Name ... end`** (in-memory) and **`durable actor Name ... end`** (SQLite WAL + snapshots) ([`services.rs`](../crates/mo-check/src/services.rs), [`durable_actors.rs`](../crates/mo-service/src/durable_actors.rs)):
  - Standalone `service ... end` was retired in `#449` (`E0099`); durable actors now carry the full persistence, supervision, operator-view, and live-upgrade stack.
  - **Honest BEAM comparison:**

| BEAM Concept | What Mo Actually Has Today |
| --- | --- |
| Dynamic `spawn(fn)` (millions of processes) | **No.** Max 1 `actor` declaration per module; statically wired into `main` or `api`. |
| Actor-to-actor messaging / supervision trees | **No.** Actor handlers are pure `(State, Time, ...)` functions—cannot hold capabilities or call other actors. Flat restart policy (5 crashes/60s → restart; 3 restarts/10m → stop). |
| Isolated per-request / per-actor heaps & budgets | **Yes.** Real heap, stack, call-depth, and work/instruction limits. |
| Deterministic persistence & failure replay | **Better than BEAM.** SQLite WAL + snapshots, automatic failure capture, offline `mo replay`, `mo query`, `mo history`, machine-checked `promise`s on state transitions. |
| Live code upgrades | **Yes for durable actors (`mo push` + `mo rehearse`).** Typed state migrations verified offline and swapped atomically at a message boundary over `--admin-socket` (mode `0600`). |

### Layer 7: CLI, Packaging & Agent/Editor Tooling

All **22 subcommands** in [`cli.rs`](../crates/mo-cli/src/cli.rs):

- **Daily dev (7):** `check` (`--json`, `--emit=core|bytecode|symbols`, `--reuse`), `run` (`--root`, `--state-dir`, `--sandbox`, `--record`, `--inspect-socket`), `test` (`--only`, `--in`, `--jobs`, `--chaos`, `--mutants`, `--coverage`), `format` (`--stdin`), `fix`, `doc`, `guide` (`--reference`).
- **Packaging & deps (4):** `build` (self-contained binary bundler + Mach-O sign), `emit` (portable `.bc`), `install` (launcher script; `--app` desktop bundler requires `experimental-gui`), `deps` (`--update`).
- **Serving & live ops (7):** `serve`, `fetch`, `push`, `rehearse`, `query`, `history`, `replay` (handles both service failures & `.motrace` files).
- **Debugging & auditing (2):** `rewind` (time-travel `.motrace` debugger), `diff` (authority/wire/state/contract diff).
- **Editor & Agent servers (2):** `lsp` (diagnostics, hover, definition, references, completion, signatureHelp, prepareRename, rename, documentSymbol, workspace/symbol, codeAction, formatting), `mcp` (14 tools: `mo_check`, `mo_diagnostics`, `mo_test`, `mo_fix`, `mo_symbols`, `mo_diff`, `mo_replay`, `mo_doc`, `mo_type_at`, `mo_hover`, `mo_definition`, `mo_references`, `mo_rename`, plus `mo rewind --mcp`).
- **Editors:** VS Code/Cursor extension, Zed extension, and `tree-sitter-mo` grammar in [`editors/`](../editors/README.md).

### Layer 8: Internals & Formal Foundations

- **Perceus Memory Management:** Whole-program borrow inference, reference counting, opportunistic in-place reuse (`RESET`/`REUSE`/`SET_FIELD`), inspectable via `mo check --reuse`.
- **Heap & VM:** Compact 16-byte values, persistent RRB-Vector `List` ([`rrb.rs`](../crates/mo-heap/src/rrb.rs)), insertion-ordered HAMT `Map`/`Set` ([`hamt.rs`](../crates/mo-heap/src/hamt.rs)), pre-decoded VM instructions with 3 hot fusions (`CompareBranch`, `AddConst`, `MovePair`, [`decode.rs`](../crates/mo-vm/src/decode.rs)), load-time bytecode verifier ([`verify.rs`](../crates/mo-bytecode/src/verify.rs)).
- **Formal Assets:**
  - **Lean 4 Core ([`formal/`](../formal/README.md)):** Kept up-to-date through Dec 3 (`#458`), with differential tests against the Rust VM.
  - **Bison LR(1) Grammar ([`grammar/`](../grammar/README.md)):** Kept up-to-date through Dec 3 (`#453`).
  - **TLA+ Models ([`models/`](../models/README.md)):** **Stale**—last updated Nov 15 (before `service` retirement, `durable actor` unification, and `api` server changes).

---

## 4. Ecosystem Stress-Test Traceability

From [mo.robertguss.com/ecosystem/overview/](https://mo.robertguss.com/ecosystem/overview/) and [mo.robertguss.com](https://mo.robertguss.com/), here is exactly what each stress-test project pulled into Mo—and whether it belongs:

| Stress-Test App | What It Forced Into Mo | Fit With Your Vision |
| --- | --- | --- |
| **Arvo** *(Rails/Inertia web framework)* | `packages/arvo/` (12 modules), `api` `scope`/`static`/`auth`/`wrap`/`job`, `Crypto`, `SecureRandom`, `Date`, `Sqlite.decode[T]` & `transaction`, `Api.Effect`. | **Core fit.** Already cleanly extracted to `packages/arvo/` in `#451`; `api` itself needs decluttering, not removal. |
| **MoDB** *(CoW B+Tree + vector DB in pure Mo)* | `Files.File` random-access I/O + advisory locks, 22+ `Bytes` endian packing prims, `BytesBuilder`, and `Bytes.dot_u16_be_biased`/`dot_u8_biased` *(already pruned in `#448`)*. | **Mostly detour.** Basic binary `Files.File` & endian `Bytes` are fine stdlib utilities, but trying to build a storage engine in an interpreted VM is the wrong workload. |
| **Motet** *(Personal AI agent roster)* | Outbound HTTP-to-SSE relay (`sse_relay.rs`, `Api.SseRelay` — which caused a real P7 SSRF capability bypass fixed in `#447`), `SseBroker`, `HMAC-SHA1`, `X-Mo-Peer-Ip`, streaming `Http`. | **Mixed.** Streaming `Http` client is essential; baking an app-specific outbound SSE proxy relay into `mo-service` was a shallow shortcut. |
| **Mosh** *(Deterministic coding agent harness)* | `Command.Process` (`spawn`, `poll_output`, stdin), `mo check --emit=symbols`, `mo run --sandbox`, Landlock/seccomp/Seatbelt confinement. | **Strong fit.** Already cleanly consolidated into `check`/`run` in `#448`, though `Command` has 12 `*_raw` hostops to clean up. |
| **Vellum** *(AI workspace with 17 MCP tools)* | `api` `mcp "/path"` clauses, WebSockets + `ws_hub.rs` (1,003 lines), SSE pub/sub. | **Core fit, heavy implementation.** MCP + WebSockets/SSE belong in your web story, but hardcoding hub/broker machinery inside `mo-service` should be reconsidered. |
| **Mobrowse** *(Zero-Chromium browser engine in Mo)* | **`crates/mo-gui` (4,916 LOC)**, `tiny-skia` + `cosmic-text` + `winit` + `softbuffer` + `arboard`, **17 `DISPLAY_*` hostops** (13 `*_raw`), `lib/display.mo` (1,132 lines), `mo install --app`, `--inspect-socket`. | **Pure premature detour.** Directly contradicts your vision and bloats every default `mo` build, hostop table, and binary size. |

---

## 5. First-Principles Audit: Keep / Redesign / Cut

### Tier 1 — Crown Jewels (Keep & Protect Fiercely)

These are the reasons Mo is genuinely original and worth existing:

1. **The Core Language:** Calm Ruby/Elixir syntax + algebraic types + exhaustive `case` + `Option`/`Result` + `try` + exact `Decimal` + Bison-verified unambiguous grammar + Lean 4 Core.
2. **Object-Capability Security + Deterministic Fakes:** Zero ambient authority, monotonic narrowing, `mo.toml` capability ceilings (`allow = [...]`), and in-memory fakes for every capability.
3. **Human-Verification Suite:** `examples`, non-vacuous `promise`, `mo diff` (authority/wire/state/contract), `--chaos`, `--mutants`, `.motrace` flight recorder + `mo rewind`, `mo fix`, and `mo mcp` / `mo lsp`.
4. **Pure Safe Rust Single-Binary Toolchain:** Zero `unsafe`, zero OpenSSL, zero system SQLite, fast `mo check`/`mo test`, 2.7 ms `mo build` cold start, no gigabytes of `target/` build directories.
5. **Typed `Sqlite`, `Json`, `Http`, `Command`, and `packages/arvo/`:** Pragmatic, everyday building blocks that directly serve Web + CLI + Agent workloads.

### Tier 2 — Right Goal, Shallow or Awkward Today (Redesign From First Principles)

1. **`crates/mo-service` & `api` Architecture (30k LOC God-Crate):**
   - Right now `api` is a giant compiler-special-cased DSL whose runtime ([`api_server.rs`](../crates/mo-service/src/api_server.rs), 4,983 lines) hardcodes WebSocket room hubs (`ws_hub`), SSE pub/sub brokers (`sse_broker`), outbound HTTP-to-SSE proxy relays (`sse_relay`), OpenAPI HTML rendering, `/__mo` HTML inspector, background job runners, and static file serving.
   - **First-principles question:** What belongs in the **language/runtime core** (e.g. a clean HTTP/WS/SSE server capability + `api` route typing) vs. in **normal Mo library packages like Arvo**? Right now the boundary is completely blurred.
2. **Concurrency (`Task`) & the Actor Model:**
   - [`lib/task.mo`](../lib/task.mo) being intercepted by magic filename matching (`"Task."` + `task.mo`) in [`mo-vm/src/task.rs`](../crates/mo-vm/src/task.rs) is a fragile bolt-on.
   - Meanwhile, `actor` / `durable actor` gives you great deterministic state machines, **but** if you expect Elixir/BEAM-style actors (dynamic spawning, supervision trees, actors doing I/O or talking to each other), you'll keep bumping into the wall that Mo actors are pure compile-time singletons. You need an intentional decision: **keep pure deterministic state-machine actors + add a clean first-class concurrency primitive, OR design true BEAM-like processes.**
3. **The `*_raw` String-Error ABI Sprawl (37 hostops + 22 prims):**
   - Newer features (`Command`, `Crypto`, `Regex`, `Compress`, `Websocket`, `Network`, `Sqlite`) pass raw tuples and `Text` error strings across `hostops.def`/`prims.def` and re-parse them in Mo (`parse_error(raw: Text)`). That's brittle technical debt that will bite you when stabilizing `MOBC` v1.0.
4. **Compute Performance & Honest Positioning of `mo build`:**
   - Decide whether 3x–5.5x slower than Python on tight `List`/`Map` loops is acceptable for v1 (it *is* fine for I/O-bound web/CLIs, *not* fine if you want Mo to replace Go/Rust for CPU-heavy tools like `moloc` or parsers). Either fix VM/RRB/HAMT hot-path overhead or plan a real JIT/AOT backend—and stop calling `mo build` "native executables" in docs until it actually compiles to native code.
5. **Doc-vs-Code Truth Sync:**
   - [`docs/ROADMAP.md`](ROADMAP.md), [`README.md`](../README.md), and [`docs/design/roadmap-to-1.0.md`](design/roadmap-to-1.0.md) currently claim `Display` is quarantined (false in `Cargo.toml`), `mo build` produces native executables (misleading), and TLA+ `models/` cover current durable actors (stale since Nov 15).

### Tier 3 — Premature Detours & Dead Weight (Cut / Evict Completely)

1. **Fully rip out `Display` / `crates/mo-gui` / `lib/display.mo` / `mo install --app` / `--inspect-socket`:**
   - Don't leave it "half-quarantined" with `tiny-skia` and `cosmic-text` still linked into every default binary and 17 `DISPLAY_*` hostops baked into the VM. Either delete it completely from Mo core (cleanest!) or move it out of `hostops.def`/`mo-host`/`lib/` entirely.
2. **Delete vestigial `Simulation` & retired `service` remnants:**
   - Remove `Simulation` from `CAPABILITY_NAMES` & `BUILTIN_TYPES` in [`types.rs`](../crates/mo-check/src/types.rs), and clean up leftover `service` terminology in `mo-cli` help strings and `mo-service` internals.
3. **Cut app-specific server hacks (`SseRelay` / `X-Mo-Sse-Relay`, `HMAC-SHA1` if only for one webhook, etc.):**
   - `SseRelay` exists only to bridge Motet's streaming LLM relay through `mo-service` and already caused a P7 SSRF bug. Once Mo has clean streaming HTTP responses + `Task` concurrency, you don't need a hardcoded outbound-proxy relay inside the runtime.
4. **Audit the 22 CLI commands & 40 stdlib modules before "1.0":**
   - Go's standard library succeeded because every package was deliberately designed, not generated in a 48-hour sprint. Audit the Dec 3–4 additions (`Toml`, `Csv`, `Cli`, `Url`, `Path`, `Uuid`, `Regex`, `Compress`, `Tz`, `Websocket`, `BTreeMap`, `PriorityQueue`)—keep the clean ones, simplify or drop the half-baked ones.

---

## 6. Getting Back in the Driver's Seat (Re-Orientation Plan)

> [!CAUTION]
> **Do NOT cut "Mo 1.0" right now.** Even though AI labeled `main` as `v0.9.5 Gate 2 Release Candidate`, shipping 1.0 before *you* understand, trust, and own the design locks in shallow bolt-ons (like 17 `DISPLAY_*` hostops, 37 `*_raw` seams, and `Task`'s filename hook) forever.

Here is a calm, 4-step sequence to take back ownership of Mo:

1. **Step 1 — Freeze Features & Re-Establish Human Governance:**
   - Declare a hard pause on new language features.
   - Adopt a simple rule for AI work going forward: **no PR touches `crates/mo-def/defs/` (new opcodes, hostops, primitives) or `crates/mo-syntax/` (new keywords/grammar) without a short plain-English design memo approved by you first.** That one rule prevents another 48-hour runaway sprint.
2. **Step 2 — The "Clean House" Pass (Subtract Before Designing):**
   - Rip out `Display` / `mo-gui` / `DISPLAY_*` hostops / `lib/display.mo` / `mo install --app` (instant removal of ~6,000+ LOC, `tiny-skia`, `cosmic-text`, `winit`, and 17 hostops!).
   - Clean up vestigial `Simulation` / `service` artifacts and sync `README.md` / `docs/ROADMAP.md` to match code truth.
3. **Step 3 — Re-Familiarize Yourself With Mo Hands-On (Low Stakes):**
   - Pick **one real 100-line CLI** and **one real small web API (with Arvo)** and walk through them together—reading the `.mo` syntax, running `mo check`, `mo test`, `mo diff`, `mo build`, and `mo serve`—so Mo feels *familiar in your bones* again instead of like a black box built by AI.
4. **Step 4 — Three Calm, First-Principles Design Sessions (One at a Time):**
   - **Session A (Web & `api`):** Draw the clean line between Mo's HTTP server core vs. Arvo (FastAPI/Rails ergonomics without a 30k-LOC runtime god-crate, and kill `SseRelay`).
   - **Session B (Actors & Concurrency):** Decide what Mo's BEAM story truly is (pure deterministic state machines vs. dynamic/effectful actors) and replace `Task`'s VM magic-string hook with a real design.
   - **Session C (Stdlib, ABI & Speed):** Clean up `*_raw` seams, audit the 40 stdlib modules, and decide your performance bar (faster VM vs. Cranelift AOT).

---

*External sources cited:*
- [Mo Ecosystem Overview](https://mo.robertguss.com/ecosystem/overview/)
- [Mo Homepage](https://mo.robertguss.com/)
- [Robert Guss GitHub Profile](https://github.com/robertguss) & [Profile README](https://raw.githubusercontent.com/robertguss/robertguss/main/README.md)
