# Roadmap

Mo evolves through concrete engineering milestones backed by real programs and verification, not calendar dates.

For the canonical multi-phase engineering roadmap toward Mo 1.0 (Phases 0–4, architectural convergence decisions, Public Beta Gate 1, and Mo 1.0 Gate 2), see [Master Roadmap to Mo 1.0](design/roadmap-to-1.0.md).

## Shipped (`v0.8.0`, pure safe Rust)

Everything below is implemented and tested on `main`:

- **Core language & front end:** Unambiguous Bison-verified grammar (`grammar/mo.y`), recursive-descent parser with single-cause error recovery, 100-column comment-preserving formatter (`mo format`, `--stdin`), whole-program type/ability/capability/exhaustiveness checker (`mo check`, `mo fix`), monomorphizing lowering to Mo Core, `mo mcp`, `mo lsp`, and `mo.toml` + `mo.lock` path and Git dependency management (`mo deps`).
- **Formal core & verification:** Mo Core formalized and proven type-safe in Lean 4 (`formal/`), differential tests comparing the pure-Rust compiler and VM against Lean, and TLA+ protocol models (`models/`).
- **Perceus codegen, verified bytecode & pure-Rust VM:** Whole-program borrow inference, reference counting, opportunistic in-place reuse (`RESET`/`REUSE`/`SET_FIELD`), `MOBC` v0.3 binary format and load-time verifier, portable `.bc` execution (`mo emit`, `mo run FILE.bc`), `mo install` launcher packaging, deterministic flight recording & time-travel debugging (`.motrace`, `mo replay`, `mo rewind`), and an 18-crate `#![forbid(unsafe_code)]` Rust workspace with zero OpenSSL and zero system `libsqlite3` dynamic linkage.
- **Executable specifications & diffs:** Code-first `promise` blocks with automatic non-vacuity checking, `examples`, `test`, deterministic input generation and shrinking, automatic `service`/`actor` crash-recovery testing, chaos simulation (`--chaos`), opt-in mutation auditing (`mo test --mutants`), and structural/behavioral diffing (`mo diff`).
- **Outside-world capabilities & standard library:** Directory-confined `Files`/`ReadFiles`/`Files.File` (random-access binary I/O), `Network` (TCP + TLS 1.2+ via `rustls`, `allow_hosts`), `Http` client, `Sqlite` (WAL mode, authorizer guards, typed `Sqlite.decode[T]`, `Sqlite.transaction`), `Command` (shell-free, program/folder allowlists, Linux Landlock + seccomp confinement), `SecureRandom`, pure-Rust `Crypto`, `Date`, `Unicode16`, and compiler-derived `Json` ability.
- **Concurrent `api` servers, `actor`s & Arvo web framework:** Multi-worker HTTP/1.1 & HTTPS `api ... end` servers (`scope`, `wrap` middleware, confined `static` mounts with `ETag`/`304`, type-driven `auth`, exhaustive `status`, WebSockets & SSE, automatic OpenAPI 3.1 + `/docs`, background `job`s, `--watch` reload, zero-socket `ApiTest.send`), composable in-process `actor` / `durable actor` capabilities, and the 12-module pure-Mo [Arvo](arvo.md) web framework (`packages/arvo/`) with [`examples/arvo-starter/`](../examples/arvo-starter/README.md).
- **Durable MCP `service`s, introspection & live upgrades:** SQLite snapshot + recovery-log persistence, crash supervision, mode-`0600` `--admin-socket` operator views, immutable `mo fetch` exports, offline `mo history`/`mo replay`/`mo query`, offline `mo rehearse`, and atomic typed live upgrades via `mo push`.
- **Real programs & editor support:** Thirteen sample programs (`examples/`), ten CLI tools (`tools/`, including `mox`, `moloc`, `moq`, and `mo-harness`), six services (`services/`), and Zed + Cursor/VS Code editor extensions (`editors/`).

## Roadmap to 1.0

See [Master Roadmap to Mo 1.0](design/roadmap-to-1.0.md) for full details and per-phase exit gates:

- **Phase 0 (`v0.7.0` — Shipped):** Closed remaining capability/inspector security gaps, removed specialized quantized dot primitives, feature-gated desktop OS windowing behind `experimental-gui`, consolidated CLI surface (`22` → `20` commands), repaired performance benchmarks, and enforced bidirectional reference conformance.
- **Phase 1 (`v0.8.0` — Shipped):** Unified `service`, `actor`, and `durable actor` on one durable store, moved MCP into `api`, added package-scoped module namespaces + MVS, extracted `arvo` into a first-party `mo.toml` package, and froze the `v0.8` surface syntax (`as "wire_name"`, omit-`None` `Json`, scientific floats, byte literals, dynamic `stop expr`, user abilities, multi-char generics, fallible `main`, scoped capability closures).
- **Phase 2 (`v0.8.5` — Stdlib Battery Pack & Structured Concurrency):** Zero-allocation `Map`/`Set` cursors, core 1.0 stdlib modules (`Url`, `Path`, `Regex`, `Cli`, `Base64`, `Csv`, `Toml`, `Ndjson`, `Uuid`, `Compress`, `Tz`), per-read `idle_timeout` streaming `Http` & `WebSocket` client, and deterministic `Task.all`/`Task.race`.
- **Phase 3 (`v0.9.0` — Public Beta Gate):** Content-addressed incremental compiler, full `mo lsp` in VS Code & Zed, slimmed Quickstart `mo guide` + `mo doc`, checkpointed $O(1)$ `mo rewind` v2, and Public Beta launch.
- **Phase 4 (`v0.9.5` — Gate 2 Release Candidate):** Compact values, persistent lists, ordered maps and sets, and a pre-decoded VM. Package standalone executables with `mo build`, report constructor reuse and test coverage, confine children with Linux Landlock and seccomp or macOS Seatbelt, and verify baseline wire fixtures and the head-to-head suite.
