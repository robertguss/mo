# Mo Master Plan & Phased Roadmap to 1.0 (Phases 0–4)

## Goal Description

Mo (now at **`v0.8.0`**, after shipping Phases 0–1 on top of the `v0.6.1` baseline) already possesses a structural foundation designed for an AI-first language: **zero ambient authority with built-in deterministic fakes**, **co-located executable specifications (`examples`, non-vacuous `promise`, and `mo diff` behavioral contract verification)**, **Perceus value semantics**, and a **pure-Rust toolchain backed by a Bison LR(1) grammar, Lean 4 Core proofs, and TLA+ models**.

This **Master Plan** solidifies the complete, ordered roadmap from `v0.8.0` through **Public Beta (`v0.9.0`, Gate 1)** and **Mo `1.0.0` Launch (Gate 2)**. Each phase is designed as a self-contained milestone broken into small, verifiable PR slices.

### The Mo 1.0 Identity Contract

- **What Mo 1.0 IS:** An AI-first, human-verified language and single-binary runtime for **capability-confined CLIs, autonomous coding/research agent harnesses, data/ETL pipelines, and single-binary web/API backends**.
- **What Mo 1.0 Core IS NOT:** A desktop GUI widget/browser engine (`Display` / `crates/mo-gui` windowing is quarantined onto an opt-in experimental track outside the 1.0 language spec and default TCB) or a collection of app-specific compute kernels (`Bytes.dot_*_biased` removed in favor of general VM/Cranelift speed).

```mermaid
flowchart TD
    V06["Baseline (v0.6.1)"] --> P0["Phase 0: Security Hardening, Scope Pruning & Spec Truth-Sync (v0.7.0)"]
    P0 --> P1["Phase 1: Actor/API Runtime Unification, Package Namespaces & Language Freeze (v0.8.0)"]
    P1 --> P2["Phase 2: 1.0 Stdlib Battery Pack, Streaming Agent I/O & Structured Concurrency (v0.8.5)"]
    P2 --> P3["Phase 3: Fault-Tolerant LSP/MCP, Lean Agent Guide & True Time-Travel (v0.9.0)"]
    P3 --> G1(["Gate 1: Public Beta Promotion & Early Adopters (v0.9)"])
    G1 --> P4["Phase 4: HAMT/RRB Collections, Cranelift Native AOT/JIT, mo build & OS Sandbox Parity"]
    P4 --> G2(["Gate 2: Mo 1.0 Release & Head-to-Head Agent Benchmark"])
```

---

## Architectural Decisions Across Phases 0–4

1. **`Display` / `crates/mo-gui` Windowing Quarantined (`experimental-gui`):** Desktop OS windowing (`winit`, `softbuffer`, `arboard`, native windowing/tray bindings) is gated behind a non-default Cargo feature (`experimental-gui`)—keeping GUI exploration unblocked while removing desktop windowing stacks from default `mo` builds, TCB claims, and the Mo 1.0 Language Reference.
2. **Unifying `service` + `actor` + `durable actor` (Phase 1):** Merge into **one** `actor` / `durable actor` construct backed by `service`'s SQLite snapshot + replay log + typed `mo push --migrate` + `mo query`/`mo history` engine, and expose MCP tools via an `mcp` clause inside `api ... end` (lifting the 16 KiB body cap and capability ban, and retiring standalone `service ... end` before 1.0).
3. **Extracting `lib/arvo/` into Flagship Package (Phase 1):** Once package-scoped module namespaces land in Phase 1.2, extract `lib/arvo/` out of `crates/mo-check` into Mo's flagship first-party `mo.toml` package (`arvo`) and decouple hardcoded `arvo_jobs` SQL from `crates/mo-service`.
4. **Front-Loaded Pre-1.0 Breaking Cleanups (Phases 0–1):** Removing `Bytes.dot_*_biased`, retiring standalone `service ... end` in favor of `api` + `durable actor`, changing explicit generic type arguments (`f[A, B]`) from alphabetical turbofish ordering to parameter declaration order, and scoping `mo.toml` package imports are concentrated in Phases 0 and 1 so **Language Reference v1.0 syntax freezes cleanly after Phase 1**.

---

## Phased Roadmap (0 → 4)

### Phase 0: Security Hardening, Scope Pruning & Spec Truth-Sync (`v0.6.1` → `v0.7.0`)

Make every security, capability, and specification claim in the repo 100% true and CI-enforced before building new features:

- **0.1 Seal Security & Capability-Boundary Bugs:**
  - Close `P7` `X-Mo-Sse-Relay` capability bypass & SSRF ([lib/api.mo](../../lib/api.mo), [api_server.rs](../../crates/mo-service/src/api_server.rs), [sse_relay.rs](../../crates/mo-service/src/sse_relay.rs)): require explicit `Network` capability and enforce `mo.toml` `allow = [...]` ceilings plus `Network.allow_hosts` in host context (stripping forged headers).
  - Lock down `/__mo` inspector & `.motrace` secret leaks ([api_admin.rs](../../crates/mo-service/src/api_admin.rs), [api_server.rs](../../crates/mo-service/src/api_server.rs)): refuse `--inspector` on non-loopback `--bind`, validate loopback peer + `Host` header, escape HTML against DOM XSS, drop full `std::env::vars()` dumps into `TraceFile.env`, write `.motrace` files with `0600` permissions, and redact sensitive headers/secrets on HTTP downloads and `--to-test` generation.
  - Fix `--unconfined` supervision bypass in [sandbox_exec.rs](../../crates/mo-cli/src/sandbox_exec.rs) so `--timeout`, `RLIMIT_AS`/`RLIMIT_CPU`, and process-group teardown remain enforced even when Landlock/seccomp are unavailable.
  - Fix `Arvo` sub-second SQLite `TEXT` timestamp ordering in [session.mo](../../packages/arvo/src/session.mo), [audit.mo](../../packages/arvo/src/audit.mo), and [migrations.mo](../../packages/arvo/src/migrations.mo) using fixed 6-digit microsecond UTC ISO strings.
- **0.2 Prune Side-Quest Primitives, Quarantine `experimental-gui` & Trim CLI Surface:**
  - Remove `Bytes.dot_u16_be_biased` and `Bytes.dot_u8_biased` across [prims.def](../../crates/mo-def/defs/prims.def), `ops.def`, [text.rs](../../crates/mo-prim/src/text.rs), `formal/`, [library.md](library.md), and [reference/README.md](../reference/README.md).
  - Gate OS windowing (`winit`/`softbuffer`/`arboard`) and `mo install --app` behind opt-in `--features experimental-gui` ([Cargo.toml](../../Cargo.toml), [crates/mo-cli/Cargo.toml](../../crates/mo-cli/Cargo.toml), [sandbox-properties.md](sandbox-properties.md)).
  - Consolidate `mo sandbox-run` into `mo run --sandbox` and `mo index` into `mo check --emit=symbols`.
- **0.3 Repair Benchmarks & Bidirectional Reference Truth-Sync:**
  - Repair [measure.py](../../bench/performance/measure.py) for Cargo builds + dynamic sample counts, and add Python/Rust baseline comparisons (`bench/performance/`).
  - Sync [docs/reference/README.md](../reference/README.md) (`§9.2`, `§10.3`, `§11.7`, `§13.4`, `§14`, `§15`, Appendix B grammar) and extend [check_conformance.py](../../ci/check_conformance.py) with implementation → reference completeness checks.

---

### Phase 1: Runtime Unification, Package Namespaces & Core Language Freeze (`v0.7.0` → `v0.8.0`)

- **1.1 Unify `service`, `actor`, `durable actor` & Clean Up `mo-service` Networking:**
  - Unified durable actor persistence engine ([services.rs](../../crates/mo-check/src/services.rs), [durable_actors.rs](../../crates/mo-service/src/durable_actors.rs), [api_server.rs](../../crates/mo-service/src/api_server.rs)): back `durable actor` with SQLite snapshot + replay logs, failure capture, `UpgradeOld` migrations, `--admin-socket`, `mo history`, `mo fetch`, `mo query`, `mo rehearse`, and `mo push --migrate`.
  - Fix reload actor-snapshot race in [api_server.rs](../../crates/mo-service/src/api_server.rs); expose typed `mcp` clauses inside `api ... end` and retire standalone `service ... end`.
  - Replace `X-Mo-*` header smuggling with typed `Api.Effect` values; replace `tls_front.rs` loopback proxy threads with native in-worker `rustls` streams ([listener](../../crates/mo-service/src/listener/mod.rs)); separate HTTP keep-alive from [websocket.rs](../../crates/mo-service/src/websocket.rs)/SSE connection pools; decouple `mo-service` jobs from hardcoded `arvo_jobs` SQL.
- **1.2 Package-Scoped Module Namespaces, MVS & `arvo` Extraction:**
  - Replace flat global `Loader.name_index` ([load.rs](../../crates/mo-check/src/load.rs), [packages.rs](../../crates/mo-check/src/packages.rs), [deps_cmd.rs](../../crates/mo-cli/src/deps_cmd.rs)) with `(PackageId, ModuleName)` scoping and Go-style Minimal Version Selection (MVS) over SemVer tags in `mo.lock`.
  - Extract `lib/arvo/` out of embedded stdlib into a flagship first-party `mo.toml` package.
- **1.3 Pre-1.0 Core Language Ergonomics (`mo-syntax`, `mo-check`, `mo-lower`, `formal/`):**
  - Multi-char declaration-order generics (`grammar/mo.y`, [signatures.rs](../../crates/mo-check/src/signatures.rs)); scoped borrowed capability closures ([captures.rs](../../crates/mo-check/src/captures.rs)); fallible `fn main(...) : Result(Unit, E)`; explicit `else:` catch-alls and static user-defined `ability` dispatch ([abilities.rs](../../crates/mo-lower/src/abilities.rs)); real-world `Json` wire field mapping/options/`Bytes` derivation; scalar/constant ergonomics (`E1150`).

---

### Phase 2: 1.0 Standard Library, Streaming Agent I/O & Structured Concurrency (`v0.8.0` → `v0.8.5`)

- **2.1 Stdlib Harmonization & Zero-Allocation Iteration:**
  - Slot-cursor `Map`/`Set` iteration without upfront allocation ([collections.rs](../../crates/mo-prim/src/collections.rs)); `Vec<u8>`-backed `BytesBuilder` ([bytes-builder.mo](../../lib/bytes-builder.mo)); expanded `Option`, `Result`, `List`, `Map`, `Set`, `Text`, `BTreeMap`, and `PriorityQueue`.
- **2.2 Essential 1.0 Battery-Pack Modules:**
  - `Url`, `Path`, linear-time `Regex`, `Cli` flag/subcommand builder, `Base64`, `Csv`, `Toml`, `Ndjson`, `Uuid`/`Ulid`, `Compress` (`gzip`/`deflate`/`zstd`/`tar`/`zip`), `Tz`, complete `Files` (`remove_folder`, `stat`, `copy`, `temp_folder`, binary `in_memory_bytes`), and `Crypto` (`sha512`, `blake3`, `hkdf`, Ed25519/P-256 signing & keygen).
- **2.3 AI-Agent Networking, Terminal/Subprocess I/O & Structured Concurrency:**
  - Per-read `idle_timeout` streaming `Http` ([network.rs](../../crates/mo-host/src/network.rs), [http.mo](../../lib/http.mo)) so multi-minute LLM streams survive, plus connection pooling, multipart client uploads, transparent decompression, Unix domain sockets, and `WebSocket` client.
  - Binary/unbuffered `Console`, piped `stdin` & explicit env/PATH opt-in in confined [command.rs](../../crates/mo-host/src/command.rs).
  - Deterministic bounded `Task.all` / `Task.race` / `Task.map_bounded` with seeded replay in `mo test` and `.motrace`.

---

### Phase 3: Real Developer & AI-Agent Tooling → Gate 1: Public Beta (`v0.9.0`)

- **3.1 Fault-Tolerant Incremental Compiler, Real `mo lsp` & Editor Extensions:**
  - Content-addressed AST/interface/monomorph caching in [analysis.rs](../../crates/mo-cli/src/analysis.rs), partial scopes on broken buffers, full `completion`/`signatureHelp`/`hover`/`references`/`rename` in [lsp_cmd.rs](../../crates/mo-cli/src/lsp_cmd.rs), warm in-process [mcp_cmd.rs](../../crates/mo-cli/src/mcp_cmd.rs), and zero-config launchers in [extension.js](../../editors/vscode/extension.js) & [extension.toml](../../editors/zed/extension.toml).
- **3.2 Zero-Pretraining Agent Experience & True Time-Travel:**
  - Distill [agent-guide.md](../agent-guide.md) to a `<= 2,500`-token Quickstart Card + on-demand `mo doc` / `mo_doc`; add `mo fix` muscle-memory bridges; upgrade [rewind.rs](../../crates/mo-upgrade/src/rewind.rs) with embedded bytecode and periodic Perceus COW VM checkpoints.
- **3.3 Gate 1 Exit (`v0.9.0` Public Beta):**
  - Modernize `services/`, `tools/`, and `examples/arvo-starter` onto Phase 1–2 idioms, launch browser playground + refreshed docs, and open Public Beta adoption.

---

### Phase 4: Persistent Collections, Cranelift Native Speed, OS Sandbox Parity & Mo 1.0 (`v0.9.0` → `v1.0.0`)

- **4.1 Persistent COW Collections & Heap Optimization:**
  - RRB-Vector `List` and insertion-ordered HAMT `Map`/`Set` with transient unique updates in [crates/mo-heap/src/lib.rs](../../crates/mo-heap/src/lib.rs) and [table.rs](../../crates/mo-heap/src/table.rs); compact 16-byte `Value`; non-atomic `Cell<usize>` `HeapBudget`; deeper `mo-lower` field-split reuse and `mo check --reuse` ([simulation.rs](../../crates/mo-vm/src/simulation.rs)).
- **4.2 Cranelift JIT/AOT Backend & Native `mo build`:**
  - Pure-Rust Cranelift backend compiling verified `MOBC` bytecode to `x86_64`/`aarch64` machine code preserving Perceus RC, overflow/budget checks, and Lean Core parity; standalone native executable emission in [install.rs](../../crates/mo-cli/src/install.rs); `mo test --coverage`.
- **4.3 Cross-Platform OS Confinement & Mo 1.0 Launch:**
  - macOS Seatbelt and Windows Job Object + Restricted Token confinement in [confine.rs](../../crates/mo-host/src/confine.rs); reproducible head-to-head AI-agent benchmark suite (Mo vs Python vs TypeScript vs Rust); freeze `Language Reference v1.0`, `MOBC v1.0`, and `MOSV v1.0` → **Release Mo 1.0.0**.

---

## Milestone Exit Matrix

| Phase | Target | Exit Criteria |
| --- | --- | --- |
| **Phase 0** | `v0.7.0` | `P7` SSE-relay & `/__mo` leaks closed; `dot_*_biased` removed; `experimental-gui` feature-gated; `measure.py` + bidirectional `check_conformance.py` green. |
| **Phase 1** | `v0.8.0` | Unified `actor`/`durable actor` + `api` (with MCP) live; `mo.toml` package namespaces + MVS live; `arvo` extracted as external package; surface syntax frozen. |
| **Phase 2** | `v0.8.5` | Zero-alloc `Map`/`Set` iteration; core 1.0 stdlib modules shipped; idle-timeout streaming `Http` + `Task.all`/`Task.race` passing chaos & `.motrace` replay tests. |
| **Phase 3** | `v0.9.0` (**Public Beta**) | `mo lsp` completion + broken-buffer hover/def live in VS Code & Zed; `mo guide` <= 2,500 tokens + `mo doc`; $O(1)$ `mo rewind` v2; all `services/` & `tools/` modernized. |
| **Phase 4** | `v1.0.0` (**1.0 Launch**) | RRB/HAMT $O(\log N)$ shared updates; Cranelift native backend + single-binary `mo build`; Linux/macOS/Windows sandbox parity; head-to-head AI benchmark published. |

*(Historical note: this document supersedes the earlier roadmap notes in [vision-and-roadmap.md](vision-and-roadmap.md).)*
