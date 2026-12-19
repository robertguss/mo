# Mo

**An open-source programming language and single-binary runtime for living software.**

> **Pre-release (`0.9.5`) and under active hardening.** There is no race to `1.0`. Read the
> [Mo Constitution](docs/CONSTITUTION.md), [Master Roadmap](docs/ROADMAP.md), and
> [Sandbox Properties](docs/design/sandbox-properties.md) for current scope, non-goals, and open
> security/runtime gaps. The Rust toolchain targets Linux and Apple Silicon macOS (PR and nightly CI
> currently run on Linux `ubuntu-24.04`, with release-build smoke checks on macOS; full Apple Silicon
> CI is tracked in Phase 5.3). Report issues on
> [GitHub](https://github.com/robertguss/mo/issues).

---

## What Mo combines

- **Calm, unambiguous syntax:** Keyword/`end` blocks, no `null`, no exceptions, no warnings, one
  100-column formatter (`mo format`), and an executable Bison LR(1) grammar (`grammar/mo.y`).
- **Rust-like types without a borrow checker:** Algebraic `struct`/`enum`, exhaustive `case`,
  explicit `Option`/`Result` with `try`, 128-bit `Decimal`, checked 64-bit `Int`, and Perceus
  borrow inference + in-place reuse (`RESET`/`REUSE`/`SET_FIELD`) on acyclic reference-counted
  heaps.
- **Explicit capabilities:** Zero ambient authority in Mo source. `main` declares every capability
  it uses, capabilities narrow monotonically (`within`, `read_only`, `allow_hosts`, `allow_bind`,
  `allow_programs`), and every capability has an in-memory fake for deterministic zero-I/O tests.
- **Living services & built-in verification:** Isolated-heap `process`es, `durable actor`s with
  SQLite logs, offline `mo replay`/`mo rewind`/`mo rehearse`, typed live upgrades (`mo push`),
  executable `examples`/`promise`s, VOPR `--sim --chaos`, `mo statechart`, `mo diff`, and
  `mo bench`.
- **Verification status (honest scope):** Lean 4 (`formal/MoCore/`, 44 modules / 258 theorems)
  proves type safety over pure sequential Mo Core + 28 of 148 `IoOp`s (120 `IoOp`s, 7 primitive
  families — `Unicode16`, `Regex`, `Compress`, `Tz`, `Crypto`, `Json`, `Sim` — plus BEAM processes,
  `HttpServer`, `Network`, `Sqlite`, `Command`, Perceus RC, and JIT are not proven in Lean). TLA+
  (`models/`) checks 4 finite abstract specs (27 configs, 21 negative controls) covering failure
  capture, state export, single-actor swap, and 4-process supervision with `CodeServer` two-version
  hot swap (omitting multi-actor hybrid upgrades and multi-core worker threading). Open security,
  confinement, and CI gaps are tracked in [docs/ROADMAP.md](docs/ROADMAP.md) and
  [docs/design/sandbox-properties.md](docs/design/sandbox-properties.md).

---

## A taste of Mo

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

---

## Quick start

Install via Homebrew (Apple Silicon macOS / `x86_64` Linux) or build from source (Rust edition 2024):

```sh
brew install robertguss/tap/mo
```

```sh
git clone https://github.com/robertguss/mo
cd mo
cargo build --release --bin mo
```

Try it:

```sh
./target/release/mo --version
./target/release/mo guide
./target/release/mo doc List.map
./target/release/mo run examples/greet.mo Ada
./target/release/mo test examples/account.mo
./target/release/mo test examples/arvo-starter/main.mo
./target/release/mo build examples/greet.mo -o greet && ./greet Ada
```

### Editors (`mo lsp` & `mo format --stdin`)

Ensure `mo` is on `$PATH` (`cargo install --path crates/mo-cli` or Homebrew):
- **Cursor / VS Code:** Run `sh editors/vscode/install.sh` and reload; enable format-on-save with
  `"editor.defaultFormatter": "mo-lang.mo-language"` under `"[mo]"`.
- **Zed:** Open **Install Dev Extension** and select `editors/zed`; configure external formatter
  `mo format --stdin`.
- **Neovim / other LSP clients:** Start `mo lsp` over stdio for `.mo` files.

---

## CLI overview

Run `mo --help`, `mo guide`, or `mo guide operations` for full flags.

| Command | Purpose |
| --- | --- |
| `mo check FILE` | Whole-program type, ability, capability, reuse, and recipe (`--recipe`) checks (`--json`). |
| `mo run FILE [ARGS...]` | Run `.mo` or `.bc` (`--engine vm\|jit`, `--root`, `--state-dir`, `--sandbox`). |
| `mo test FILE` | Run `examples`, `promise`s, `test`s, `*_test.mo` (`--black-box`), `--receipt`, `--mutants --changed`, `--sim --chaos`, `--coverage`. |
| `mo format` / `mo fix` | Canonical 100-column formatter (`--stdin`) and unambiguous compiler quick-fixes. |
| `mo emit` / `mo build` / `mo install` | Emit `MOBC` v0.5 `.bc`, bundle standalone bytecode executable, or install launcher to `~/.local/bin`. |
| `mo serve FILE` | Serve `durable actor`s or hybrid `durable actor` + `HttpServer`/`Web`/`Mcp` apps (`--data`, `--admin-socket`). |
| `mo fetch` / `mo push` / `mo rehearse` / `mo history` / `mo query` | Export `.moex` state, push/rehearse typed live upgrades, inspect stopped data dirs, and run pure state queries. |
| `mo replay` / `mo rewind` | Offline actor-failure/trace replay (`--fix`, `--to-test`) and VM instruction rewind on `.motrace`. |
| `mo diff` / `mo statechart` / `mo bench` | Contract/wire/capability diff alarms, bounded actor statechart explorer, and release-only `A/B` benchmark runner. |
| `mo deps` / `mo kit` | Fetch/lock `mo.toml` git deps (`allow = []` default ceiling) and copy embedded owned kits (`kits/`). |
| `mo mcp` / `mo lsp` / `mo guide` / `mo doc` | Agent MCP stdio server, editor LSP stdio server, embedded guides, and library signature lookup. |

---

## Repository layout

Code is the source of truth; prose is kept minimal by design.

- **`crates/`** — 18 Rust crates (`17` `#![forbid(unsafe_code)]` crates plus optional `mo-jit`
  confining two `unsafe` blocks and one empty `unsafe fn free_memory` to its 79-line
  `crates/mo-jit/src/trampoline.rs`), zero OpenSSL, zero system `libsqlite3`.
- **`lib/`**, **`kits/`**, **`recipes/`** — Embedded Mo standard library (mapped in
  [docs/design/library.md](docs/design/library.md)), owned kit scaffolds, and spec recipes.
- **`examples/`**, **`tools/`**, **`services/`** — Sample apps (including `examples/arvo-starter/`),
  Mo-written CLIs, and services (`services/task-queue/` et al.).
- **`formal/`**, **`grammar/`**, **`models/`**, **`tests/`**, **`bench/`** — Lean 4 `MoCore`,
  executable Bison LR(1) grammar, TLA+ models, golden/diagnostic corpora, and benchmarks.

## Essential documentation

- [Mo Constitution](docs/CONSTITUTION.md) — Charter, non-goals, and locked architectural decisions.
- [Master Roadmap](docs/ROADMAP.md) — Active hardening phases, deletions, and exit gates.
- [Mo Language Reference](docs/reference/README.md) — Full language specification (`mo guide --reference`).
- [Agent Guide](docs/agent-guide.md) & [Agent Operations](docs/agent-operations.md) — Embedded CLI/ops guides (`mo guide`).
- [Sandbox Properties](docs/design/sandbox-properties.md) — Security properties (P1–P11), threat model, and open gaps.
- [Library Map](docs/design/library.md) — CI-checked map of primitives and hostops (`sh ci/library_map.sh`).

## Running checks

```sh
bash ci/check.sh rust     # comment hygiene, fmt, clippy, tests, docs, safety/linkage audit, release build
bash ci/check.sh          # full suite: rust, drivers, bench, lean, static, models (CI=1 fails on missing tools)
```

## License

Dual-licensed under [Apache-2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT).
