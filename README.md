# Mo

**An open-source programming language and single-binary runtime for living software.**

Mo is designed for a world where AI agents write a growing share of code, humans read and verify the logic, and services are inspected, diagnosed, and evolved while they run.

> **Mo is pre-release and under active architectural evolution.** There is no race to `1.0`. Read the [Mo Constitution](docs/CONSTITUTION.md) and [Master Roadmap](docs/ROADMAP.md) for current scope, non-goals, and active milestones. The pure safe Rust toolchain targets Linux and Apple Silicon macOS. Send feedback through [GitHub Issues](https://github.com/robertguss/mo/issues).

---

## Why I built Mo

Mainstream languages force an uncomfortable choice: scripting languages make iteration fast but hide bugs behind `null`, exceptions, and ambient I/O; systems languages provide safety and speed at the cost of borrow-checker friction; actor runtimes solve fault isolation but still let any dependency reach the filesystem or network silently.

I built Mo to bring four ideas together in one cohesive tool:

- **Written by agents, verified by humans.** Inspired by Matz's philosophy of developer happiness, `.mo` files stay calm, concise, and unambiguous—a joy for humans to review and straightforward for agents to generate and fix.
- **Rust's guarantees without Rust's friction.** Algebraic types, exhaustive pattern matching, explicit `Option`/`Result`, exact 128-bit `Decimal` arithmetic, and Perceus in-place memory reuse—with **no borrow checker** and **no GC pauses**.
- **Security by construction.** Zero ambient authority. `main` declares every capability it needs, capabilities can only be narrowed (`within`, `read_only`, `allow_hosts`, `allow_programs`), and every capability has a deterministic in-memory fake for zero-I/O testing.
- **A runtime built for operations.** Isolated per-request heaps, composable in-process `actor`s, `durable actor`s served over MCP, live Unix-socket operator views, offline failure replay, structural & behavioral diffing (`mo diff`), and typed live upgrades.

Read the governing charter and locked architectural decisions in the **[Mo Constitution](docs/CONSTITUTION.md)**.

---

## What Mo is based on

Mo stands on proven foundations from five lineages plus a formal core:

| Influence | What Mo draws from it |
| --- | --- |
| **Elixir & the BEAM** | Share-nothing per-process heaps, instruction/memory budgets, supervision ("let it crash"), composable `actor`s, live introspection, and hot code upgrades. |
| **Rust** | Algebraic data types (`struct`/`enum`), exhaustive `case` matching, explicit `Option`/`Result` with `try`, checked arithmetic, single-binary distribution, and a `#![forbid(unsafe_code)]` core Rust toolchain (with Cranelift JIT native entry isolated to a 45-line trampoline). |
| **Koka & Perceus** | Pure value semantics compiled with whole-program borrow inference, precise reference counting, and opportunistic in-place memory reuse (`RESET`/`REUSE`/`SET_FIELD`). |
| **Elm** | Helpful, single-cause diagnostics (`E####`) with exact source spans, zero warnings, structured `--json` output, and automatic fixes via `mo fix`. |
| **Object-Capability Security** | Zero ambient authority (following Capsicum, WASI, and `cap-std`): explicit capabilities, monotonic narrowing, and kernel-enforced directory/process confinement (`openat2` `RESOLVE_BENEATH`, Linux Landlock + seccomp). |
| **Formal Verification** | Mo Core is defined and proven type-safe in **Lean 4** ([`formal/`](formal/README.md)), the syntax is proven unambiguous by **Bison** ([`grammar/`](grammar/README.md)), and service protocols are model-checked in **TLA+** ([`models/`](models/README.md)). |

The earlier research experiments and Lean proofs of Mo's memory-reuse rules are archived in [robertguss/mo-v2](https://github.com/robertguss/mo-v2).

---

## A taste of Mo

### Pure domain logic with executable `promise`s and `examples`

```mo
module Account
expose Account, AccountError(..), open, deposit, withdraw

struct Account
  owner: Text
  balance: Decimal
end

enum AccountError
  InvalidAmount
  InsufficientFunds(short_by: Decimal)
end

fn open(owner: Text) : Account
  Account(owner: owner, balance: 0)
end

fn deposit(account: Account, amount: Decimal) : Result(Account, AccountError)
  return Error(InvalidAmount) if amount <= 0
  var after = account
  after.balance += amount
  Ok(after)
end

fn withdraw(account: Account, amount: Decimal) : Result(Account, AccountError)
  promise
    result is Ok(after) implies after.balance >= 0
    result is Ok(after) implies after.balance == account.balance - amount
  end

  examples
    withdraw(Account(owner: "ada", balance: 100.00), 30.00) ==
      Ok(Account(owner: "ada", balance: 70.00))
    withdraw(Account(owner: "ada", balance: 100.00), 100.01) ==
      Error(InsufficientFunds(short_by: 0.01))
  end

  return Error(InvalidAmount) if amount <= 0
  return Error(InsufficientFunds(short_by: amount - account.balance)) if amount > account.balance
  var after = account
  after.balance -= amount
  Ok(after)
end
```

### Pure-Mo `Web.Router` + in-process `actor` + zero-socket tests

```mo
module CounterWeb
use HttpServer
use Web

struct Count
  value: Int
end

actor Counter
  state Count = Count(value: 0)
  calls add, current

  promise on add
    after.value == before.value + n
  end
end

fn add(s: Count, _now: Time, n: Int) : (Count, Int)
  (Count(value: s.value + n), s.value + n)
end

fn current(s: Count, _now: Time) : Int
  s.value
end

fn router() : Web.Router(Counter)
  Web.new[Counter]().post(
    "/add/:n",
    fn(counter, ctx)
      case Web.path_int(ctx, "n")
        Ok(n): HttpServer.text(200, "#{counter.add(n)}")
        Error(err): Web.param_error_response(err)
      end
    end
  ).get("/count", fn(counter, _ctx) HttpServer.text(200, "#{counter.current}") end)
end

test "HTTP routes and actor state run in memory with zero sockets"
  counter = Actor.start(Counter)
  app = router()
  assert Web.handle(app, counter, HttpServer.post("/add/4")).body_text == Some("4")
  assert Web.handle(app, counter, HttpServer.get("/count")).body_text == Some("4")
end
```

`mo test` runs the `examples`, generates typed inputs for the `promise`s (rejecting vacuous rules automatically), executes the `test` block in memory, and automatically runs crash-and-recovery sequences against `Counter`—all in milliseconds.

---

## Key features & design reasoning

| Area | What Mo provides | Why |
| --- | --- | --- |
| **Calm, unambiguous syntax** | Keyword/`end` blocks, no semicolons, one 100-column formatter (`mo format`), Bison LR(1) conflict-free grammar, no `null`, no exceptions, no warnings. | Eliminates ambiguity and style churn so humans review logic quickly and agents converge in fewer iterations. |
| **Executable intent** | Built-in `examples`, code-first `promise` blocks with automatic non-vacuity checking, `test`, deterministic shrinking, opt-in `mo test --mutants`, and `mo diff`. | Keeps specifications next to code so tests don't drift; `mo diff` verifies old contracts against refactored code automatically. |
| **Object capabilities & supply chain** | Explicit `Args`, `Env`, `Console`, `Files`, `ReadFiles`, `Clock`, `Random`, `SecureRandom`, `Network` (TCP + TLS 1.2+), `HttpServer`, `Processes`, `Sqlite`, and `Command` capabilities with monotonic narrowing, in-memory fakes, Layer 0 zero build-time execution, and default-deny `allow = []` dependency ceilings enforced in bytecode (`MOBC` v0.5). | Least privilege is visible in function signatures, enforced at compile time and bytecode load time, and 100% deterministic to test without mocks or containers. |
| **Perceus memory reuse** | Pure value semantics compiled with whole-program borrow inference, precise reference counting, and in-place reuse (`RESET`/`REUSE`/`SET_FIELD`). | Fast, predictable performance with zero GC pauses and zero borrow-checker annotations. |
| **Built-in abilities & exact math** | Compiler-derived `Equal`, `Order`, `Hash`, `Text`, and `Json` (including `Json.schema[T]()` and strict decoding); 128-bit `Decimal`, checked 64-bit `Int`, `BigInt`, and `Date`. | Removes JSON/serialization boilerplate and prevents silent floating-point currency or integer-overflow bugs. |
| **Web servers, Actors & Owned Kits** | Thin `HttpServer` transport + pure-Mo `Web.Router` (OpenAPI 3.1 + `/docs`, middleware, SSE, WebSockets, static mounts) and `Mcp` on isolated-heap Phase 2 `process`es, composable `actor`s, and offline owned kits (`mo kit add` from `kits/arvo-auth`, `kits/arvo-web`, `kits/worker-pool`, `kits/mcp-service`). | One standalone binary replaces an HTTP server, OpenAPI generator, job runner, and in-memory state store—zero Node or Redis in production, and full ownership of your app's auth/web source. |
| **Durable services & live ops** | `durable actor Name ... end` with SQLite snapshot and log persistence, Unix-socket `--admin-socket` operator views, immutable `mo fetch`, offline `mo replay` & `mo query`, and typed live upgrades (`mo push`, `mo rehearse`). | Separates runtime self-healing from code deployment—agents diagnose failures offline and humans review diffs before live upgrades. |
| **Pure safe Rust & verified bytecode** | 18-crate Cargo workspace (17 `#![forbid(unsafe_code)]` crates plus optional `mo-jit` quarantining two `unsafe` blocks to `trampoline.rs`), zero OpenSSL, zero system `libsqlite3`, verified `MOBC` v0.5 bytecode, embedded `lib/`, `kits/`, and docs, `mo build`, `mo emit`, and `mo install`. | Memory-safe runtime by construction, portable standalone binaries, and bytecode verified before execution. |

---

## Quick start

Install prebuilt binaries on Apple Silicon macOS or `x86_64` Linux via Homebrew:

```sh
brew install robertguss/tap/mo
```

Or build from source with a Rust toolchain (`cargo`, edition 2024):

```sh
git clone https://github.com/robertguss/mo
cd mo
cargo build --release --bin mo
```

Or install `mo` directly onto your `$PATH`:

```sh
cargo install --path crates/mo-cli
```

Try it out:

```sh
./target/release/mo --version
./target/release/mo guide
./target/release/mo doc List.map
./target/release/mo guide --reference
./target/release/mo run examples/greet.mo Ada
./target/release/mo test examples/account.mo
./target/release/mo test examples/arvo-starter/main.mo
```

Package a standalone single-binary bytecode bundle with `mo build`:

```sh
./target/release/mo build examples/greet.mo -o greet
./greet Ada
```

Package any Mo CLI tool onto `$PATH` as pre-verified bytecode with `mo install`:

```sh
./target/release/mo install tools/moloc/main.mo
moloc --help
```

For VS Code or Cursor, run `sh editors/vscode/install.sh` and reload the editor.
In Zed, open **Install Dev Extension** and select `editors/zed`. Both extensions
start `mo lsp` with the installed binary. Setup and formatter settings are in the
[editor guide](editors/README.md).

---

## The `mo` CLI

| Command | What it does |
| --- | --- |
| `mo check FILE` | Whole-program type, ability, capability, reuse, and exhaustiveness check (`--json`, `--reuse`, `--recipe DIR`, `--emit=core`, `--emit=bytecode`, `--emit=symbols`). |
| `mo run FILE [ARGS...]` | Run source (`.mo`) or bytecode (`.bc`) with `--root` and `--state-dir`. Use `mo run --sandbox FILE.mo` for source-only sandboxed runs (`--read-only`, `--allow-hosts`, `--timeout`, `--max-work`, `--json`). |
| `mo test FILE` | Run examples, promises, tests, adjacent `*_test.mo` black-box boundary suites (`--black-box`), and actor recovery checks. Add `--receipt` (deterministic Trust Receipt), `--mutants --changed` (Git diff-scoped mutation checks), `--sim --chaos` (full VOPR chaos simulation + fault shrinking), `--coverage` (`--lcov PATH`), or `--record DIR`. |
| `mo format FILE...` | Canonical 100-column formatter (`--stdin` for editor integration). |
| `mo fix FILE...` | Apply unambiguous compiler suggestions. Use `--dry-run --json` to inspect the proposed edits. |
| `mo emit FILE -o OUT.bc` | Compile and write portable, verified `MOBC` v0.5 bytecode. Re-emit older bytecode from source. |
| `mo build FILE -o OUT` | Package verified bytecode and trimmed stdlib into a standalone single-binary bundle (`--asset-dir DIR`, `--root DIR`, `--state-dir DIR`). |
| `mo install FILE` | Compile a `.mo` entry point to verified `.bc` and install an executable launcher onto `~/.local/bin`. |
| `mo serve FILE` | Serve standalone `durable actor`s or hybrid `durable actor` + `main` `HttpServer`/`Web`/`Mcp` servers. Use `--data DIR` for durable state and `--admin-socket PATH` for local operator access. |
| `mo diff [OLD] NEW` | Report 6 Trust Receipt alarms (`spec_deleted`, `spec_relaxed`, `wire_schema_breaking`, `capability_widened`, `public_api_breaking`, `migration_unverified` with `--migrate Module.fn` auto-rehearsal) and behavioral contract deltas against Git `HEAD` or `OLD`, exiting `3` on alarms (`--allow-alarms` overrides). |
| `mo statechart FILE` | Explore a compiled `actor` / `durable actor`'s reachable states deterministically, render a Mermaid `stateDiagram-v2` (`--view Module.fn`), flag shortest `promise` violations, and write runnable regression tests (`--to-test PATH`). |
| `mo bench FILE [FILE_B]` | Release-only anti-lying benchmarks (`--compare fn_a:fn_b`, alternating `A/B` trials `>= 5`, anti-DCE black-box sink, non-overlapping `[min..max]` verdicts, deterministic VM/heap/RC-reuse counters). |
| `mo fetch` | Fetch a verified, mode-`0600` state or failure export (`.moex`) over `--admin-socket`. |
| `mo push FILE` | Push a typed live upgrade (with optional migration) to a running durable actor over `--admin-socket`. |
| `mo rehearse` | Rehearse a candidate upgrade and migration offline against an exported state snapshot. |
| `mo history DIR` | Inspect a stopped service data directory (snapshots, log tail, retained failures). |
| `mo replay FILE` | Replay a retained actor failure or a flight recording offline. Verify a revision to a retained actor failure with `--fix`. Generate a redacted regression test from a flight recording with `--to-test`. |
| `mo rewind FILE.motrace` | Seek through recorded VM instructions, inspect locals, and trace variable changes. Recordings made from source carry workspace modules for offline rewind. |
| `mo query FILE FN` | Run a pure Mo query function against live service state, an exported `.moex` artifact, or a captured failure. |
| `mo deps [--update]` | Fetch and lock git dependencies declared in `mo.toml` into `.mo/deps/` and `mo.lock`. |
| `mo kit list\|show\|add` | Browse and copy offline embedded (or `--from DIR`) owned kit source files directly into your project directory. |
| `mo mcp` | Serve diagnostics, symbols, type queries, rename edits, and `mo_doc` over MCP stdio. |
| `mo lsp` | Check open buffers over LSP stdio, including incomplete edits. Offer completion, signature help, symbols, rename, formatting, and quick fixes. |
| `mo guide` | Print the quickstart. Use `mo guide operations` for the operator guide or `mo guide --reference` for the full reference. |
| `mo doc [QUERY]` | Look up embedded library signatures and reference entries. Use `--list` to browse topics. |

---

## What's in this repository

- **[`crates/`](Cargo.toml)** — 18 Rust crates: 17 `#![forbid(unsafe_code)]` crates (`mo-def`, `mo-base`, `mo-syntax`, `mo-check`, `mo-lower`, `mo-core`, `mo-codegen`, `mo-bytecode`, `mo-heap`, `mo-prim`, `mo-host`, `mo-vm`, `mo-test`, `mo-service`, `mo-upgrade`, `mo-cli`, `mo-fe`) plus optional `mo-jit` (Cranelift load-time JIT with two `unsafe` blocks quarantined to `trampoline.rs`).
- **[`lib/`](docs/design/library.md)** — Standard library written in Mo (embedded in the `mo` binary), including `Http`, `HttpServer`, `Web`, `Mcp`, `Process`, `Supervisor`, `Task`, `Json`, `Sqlite`, `Command`, `Crypto`, `Date`, and `Unicode16`.
- **`kits/` & `recipes/`** — First-party owned kit scaffolds (`arvo-auth`, `arvo-web`, `worker-pool`, `mcp-service`, embedded into `mo` for `mo kit add`) and Spec Recipes (`slugify`, `lru-cache`, verified via `mo check --recipe`).
- **[`examples/`](examples/README.md)** — Twelve core sample programs plus the full-stack **[Arvo + Inertia v2 starter](examples/arvo-starter/README.md)**.
- **[`tools/`](tools/README.md)** — Eleven real CLI programs written in Mo, including `mox` (HTTP client), `moloc` (polyglot line counter), `mopack` (deterministic `.tar.gz` release packager & SHA-256 verifier), `moq` (JSON/CSV/SQLite slicer), `gh-sync`, `dev-pulse`, `work-etl`, `mo-harness` (confined coding-agent harness), `linkcheck`, `notioncopy`, and `tally`.
- **[`services/`](services/README.md)** — Six services written in Mo: `mo-gateway` (LLM proxy & token budgeter), `mo-pocket` (backend-in-a-box), `mo-pulse` (error tracker & uptime monitor), `mo-pipe` (scheduled ETL daemon), `mo-vcr` (recording HTTPS chaos proxy), and `task-queue` (durable actor with an MCP API).
- **[`editors/`](editors/README.md)** — Language server, syntax highlighting, and format-on-save extensions for **Zed** (Tree-sitter) and **Cursor / VS Code** (TextMate).
- **[`formal/`](formal/README.md)** — Mo Core formalized in Lean 4 with mechanized type-safety, saved-state, and replay-verdict proofs, plus the `mocore` differential-testing oracle.
- **[`grammar/`](grammar/README.md)** — Executable Bison LR(1) grammar verifying syntax unambiguity across the reference, standard library, examples, tools, and services.
- **[`models/`](models/README.md)** — TLA+ models of immutable state export (`Export.tla`), failure capture (`Capture.tla`), atomic live upgrade swaps (`Swap.tla`), and the isolated-heap process scheduler & supervisor (`ProcessScheduler.tla`).

---

## Documentation

| Document | Audience | What's inside |
| --- | --- | --- |
| **[Mo Constitution](docs/CONSTITUTION.md)** | Everyone | Highest-authority charter: target workloads, non-goals, the six locked architectural decisions, and verification architecture. |
| **[Master Roadmap](docs/ROADMAP.md)** | Everyone | Single authoritative execution map of all phases, milestones, deletions, and exit gates. |
| **[Mo Language Reference](docs/reference/README.md)** | Humans & agents | Complete, self-contained specification of Mo syntax, types, capabilities, specs, and core library (`mo guide --reference`). |
| **[Agent & Build Guide](docs/agent-guide.md)** | Agents & CLI users | Practical workflow for writing, testing, serving, diffing, replaying, and upgrading Mo programs (`mo guide`). |
| **[Architecture](docs/design/architecture.md)** | Contributors & systems readers | Compiler pipeline, crate boundaries, Perceus memory model, VM, and test strategy. |
| **[Sandbox Properties](docs/design/sandbox-properties.md)** | Security readers | Threat model, numbered guarantees (P1–P11), enforcement points, verification evidence, and gaps. |
| **[Bytecode Specification](docs/design/bytecode.md)** | VM readers | `MOBC` v0.5 binary format, instruction set, ownership verifier, and text format. |
| **[Saved State Format](docs/design/saved-state.md)** | Runtime readers | On-disk `MOSV` binary format and SQLite recovery log layout. |
| **[Library Map](docs/design/library.md)** | Systems readers | Exact mapping of every core function and operator across instructions, primitives, host ops, lowering, and `lib/*.mo`. |

---

## Running checks

```sh
bash ci/check.sh rust     # fmt, clippy, workspace & doc tests, rustdoc, safety & linkage audit, release build
bash ci/check.sh          # full suite: rust, drivers, bench, lean, static, models (skips missing optional tools)
```

---

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT), at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in Mo by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.
