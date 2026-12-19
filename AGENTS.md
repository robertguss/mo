# AGENTS.md

Guidance for coding agents (Claude Code, Codex, Cursor and others) working in this repository.
`CLAUDE.md` imports this file.

## What this is

Mo is a pre-release language and runtime for "living software", designed for agents first. The
toolchain is one pure-Rust program, `mo` (`check`, `run`, `test`, `format`, `fix`, `emit`, `build`,
`install`, `serve`, `diff`, `statechart`, `bench`, `fetch`, `push`, `rehearse`, `history`, `replay`,
`rewind`, `query`, `deps`, `kit`, `mcp`, `lsp`, `guide`, `doc`), built from an 18-crate Cargo
workspace (17 `#![forbid(unsafe_code)]` crates plus optional `mo-jit` quarantining two `unsafe`
blocks and one empty `unsafe fn free_memory` to `crates/mo-jit/src/trampoline.rs`; zero OpenSSL, zero system `libsqlite3`) that compiles
a whole program from source to bytecode and runs it on its VM or Cranelift JIT.
Commit and PR titles say what the change does. Older commits and documents cite decisions as `D2xx`
and tasks as `MO-NN`; neither numbering continues, and a decision is written as the rule itself in
the code or governing document.

The documents that define correct behaviour, in order of authority (code wins on any conflict):

- `docs/CONSTITUTION.md`: the Mo Constitution — target workloads, explicit non-goals, the six
  locked architectural decisions, and verification architecture.
- `docs/ROADMAP.md`: the single live Master Roadmap — active phase, deliverables, deletions, and
  exit gates. Always check the active phase before starting work and update checkboxes as slices land.
- `docs/reference/README.md`: the Mo Language Reference. Embedded into `mo` (`mo guide --reference`)
  by `crates/mo-cli/build.rs`, alongside `docs/agent-guide.md` and `docs/agent-operations.md`.
- `docs/design/library.md`: CI-enforced map of every primitive and host operation (`sh ci/library_map.sh`).
- `docs/design/sandbox-properties.md`: runtime security properties, threat model, and known gaps.

## Governance Gate (Non-Negotiable)

Before writing code for any change in the list below, stop and present a concise plain-English
design memo to Robert (what problem it solves, what changes, what gets deleted, tradeoffs and
alternatives, and how it will be verified) and wait for his explicit approval:

1. Adding, removing, or changing language syntax, keywords, semantics, or `grammar/mo.y`.
2. Modifying any contract under `crates/mo-def/defs/` (`opcodes.def`, `ops.def`, `prims.def`,
   `hostops.def`, `limits.h`, `codes.h`, `version.def`).
3. Adding, removing, or reshaping modules in `lib/` or the capability surface.
4. Adding or removing workspace crates, bumping versions, or making `1.0` readiness claims.
5. Editing `docs/CONSTITUTION.md` or this Governance Gate.

Additional governance rules:
- Stress-test apps never dictate ad-hoc compiler DSLs or `*_raw` shortcuts.
- Never add new `*_raw` primitives or hostops; new stdlib surfaces use typed `enum` errors.
- Never push to `main` or merge a PR without Robert's explicit sign-off (ordinary Markdown docs
  outside `docs/CONSTITUTION.md`, `docs/ROADMAP.md`, `AGENTS.md`, `docs/agent-guide.md`,
  `docs/reference/README.md`, and `docs/design/library.md` are the only exception when explicitly
  delegated).
- The code is always the source of truth. Keep repository prose minimal, never write speculative
  design journals, and delete obsolete docs and code comments rather than letting them rot.

## Commands

Requires a Rust toolchain (`cargo`, edition 2024, `rustfmt`, `clippy`) and Python 3. Full CI also
uses `bison` (for `grammar/mo.y`), Lean via `elan` (`/opt/elan` is where `ci/check.sh` looks first;
the Lean version is named in `formal/lean-toolchain`), and Java + TLC (for `models/`).

```sh
cargo build --release --bin mo                 # build target/release/mo
cargo test --workspace --all-targets           # run every Rust unit & integration test
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo fmt --all -- --check
make -C grammar grammar                        # executable Bison grammar over grammar/tests, examples/, services/, the reference
sh ci/library_map.sh                           # docs/design/library.md vs crates/mo-def/defs/prims.def and hostops.def
bash ci/check.sh [group…]                      # every check; groups: rust drivers bench lean static models
ci/wait-for-results FILE [TIMEOUT]             # wait for a detached ci/check.sh run (see Waiting on checks)
```

- Warnings are errors (`cargo clippy --workspace --all-targets --all-features -- -D warnings`,
  `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`), all 17 non-JIT crates use
  `#![forbid(unsafe_code)]`, and every crate uses `[lints] workspace = true`.
- Locally, `ci/check.sh` skips checks whose optional tool is missing and says so in its summary;
  with `CI=1` a missing tool fails. A skip is not a pass.
- The `drivers` group runs Python black-box checks against `target/release/mo`
  (`ci/check_cli.py` and its `ci/cli_*.py` topic modules for CLI text/JSON goldens,
  `ci/check_golden.py`, `ci/check_errors.py`, `ci/check_format.py`, …); the `lean` group builds
  Mo Core in Lean and compares the pure-Rust toolchain with it; the `bench` group runs benchmark v0,
  the head-to-head tasks and the three Mo-written tools. CLI behaviour changes usually need an
  edit to the `ci/cli_*.py` module for that topic, to `check()` in `ci/check_cli.py`, or to the
  goldens under `tests/cli/`.

## Checks and merging

Before opening a PR, run `bash ci/check.sh rust` (format, clippy, tests, docs, safety/linkage
audit, release build) and put its last line in the PR body. Say which other groups you ran, if any;
do not run groups to be thorough, the nightly does that. A skip for a missing tool is not a pass;
`CI=1` makes it fail instead. The one exception: after editing `docs/agent-guide.md`,
`docs/reference/README.md` or `docs/design/library.md`, which the build embeds or checks, also run
`bash ci/check.sh drivers static` once.

A PR that changes a Mo program under `lib/`, `examples/` or `services/task-queue/` also runs plain
`target/release/mo test` on each changed program and puts its last line in the PR body. For the task
queue the program is `services/task-queue/queue-tests.mo`.

The `ci` GitHub Actions workflow (`.github/workflows/ci.yml`) runs on every pull request and push
to `main` with `CI=1`: `bash ci/check.sh rust static` plus targeted `drivers` and tools smoke
(`ci/check_errors.py`, `ci/check_golden.py`, `ci/check_lib.py --seconds 2`, `ci/check_cli.py`,
`ci/check_tools.py --no-hidden`).

The `nightly` GitHub Actions workflow (`.github/workflows/nightly.yml`) checks `main` daily at
07:17 UTC and on manual dispatch. It runs `rust` (with `MO_FUZZ_SCALE=10`), `static`, `drivers`,
`bench`, `lean`, and `models` with `CI=1` in parallel jobs, plus a rotating 1,000-seed VM-vs-JIT
differential check (`ci/check_jit_differential.py target/release/mo-fe --count 1000 --seed-start ...`)
and a rotating 1,000-seed Rust-VM-vs-Lean Core differential check
(`ci/check_core_differential.py target/release/mo-fe`). A red nightly is the next PR, before any
feature.

`main` requires no status check (only force-pushes are blocked). A PR gets one review and merges
when Robert says so; he lets agents merge routine Markdown-only doc PRs (never
`docs/CONSTITUTION.md`, `docs/ROADMAP.md`, `AGENTS.md`, `docs/agent-guide.md`,
`docs/reference/README.md`, or `docs/design/library.md`) only when explicitly delegated. PRs are squash-merged. Every guarantee
or performance claim requires concrete, reproducible command evidence before landing.

### Waiting on checks

A run of `ci/check.sh` takes longer than one Bash tool call allows. Start it detached with its
output in a results file, then wait for it in the foreground, in the same turn. Never end the turn
while checks run.

```sh
mkdir -p build
rm -f build/check-results.txt
nohup timeout --kill-after=30 3600 bash ci/check.sh rust >build/check-results.txt 2>&1 &
```

`rm -f` keeps an earlier run's marker out of this run's file. `timeout` ends a hung run, which then
reads as failed, so raise its 3600 seconds for a longer run. Then, in a separate
call:

```sh
ci/wait-for-results build/check-results.txt
```

Repeat that call until it exits 0 or 1. Each call waits up to 540 seconds, or the `TIMEOUT` you
pass. `TIMEOUT` 0 checks once. Give the tool call a longer timeout than that, or it dies first.

| Exit | Meaning | What to do |
| --- | --- | --- |
| 0 | The checks passed. | Report the result. A pass with skips still prints what was skipped. |
| 1 | The checks failed, the run stopped without a marker, or a minute passed with no started line. | Read what it printed and the results file. |
| 66 | The file is missing or not a regular file. | Start `ci/check.sh` first. |
| 75 | The run is still going. | Call `ci/wait-for-results` again. |

A run ends with `check.sh finished: pass` or `check.sh finished: fail`, and only the last line of
the file counts. `2>&1` matters: the `failed:` lines naming each failed check go to stderr.

## Architecture

Pipeline: source → parser (`crates/mo-syntax`) → names, types and rule checks (`crates/mo-check`) →
lowering to Mo Core and monomorphization (`crates/mo-lower`) → Core checker (`crates/mo-core`) →
bytecode compiler with reference counting, borrowing and in-place reuse (`crates/mo-codegen`) →
loader and verifier (`crates/mo-bytecode`) → VM (`crates/mo-vm`) or optional Cranelift JIT
(`crates/mo-jit`). The VM and JIT never see source, syntax trees or Core.

The 18 workspace crates live under `crates/` (`mo-def`, `mo-base`, `mo-core`, `mo-syntax`,
`mo-check`, `mo-lower`, `mo-codegen`, `mo-fe`, `mo-bytecode`, `mo-jit`, `mo-heap`, `mo-prim`,
`mo-host`, `mo-vm`, `mo-test`, `mo-service`, `mo-upgrade`, `mo-cli`).

Four shared contracts live in `crates/mo-def/defs/` (parsed at build time by `crates/mo-def/build.rs`);
changing one means updating every side that reads it:

- **Mo Core**: `formal/MoCore/` (Lean reference evaluator), `crates/mo-def/defs/ops.def`,
  and `crates/mo-core`.
- **Bytecode**: `crates/mo-def/defs/opcodes.def` and `crates/mo-bytecode`.
- **Primitives**: `crates/mo-def/defs/prims.def`. Every line needs a row in `docs/design/library.md`
  (`sh ci/library_map.sh`).
- **Capability operations**: `crates/mo-def/defs/hostops.def` and `crates/mo-host`. All
  outside-world effects go through capabilities, which have real and fake implementations.

## Rust rules (Adapted Tiger Style)

- `#![forbid(unsafe_code)]` in all 17 non-JIT crates (`crates/mo-jit/src/trampoline.rs` is the sole
  quarantined exception) and `[lints] workspace = true` in every crate.
- Zero OpenSSL (`libssl`/`libcrypto`) and zero system `libsqlite3` dynamic linkage.
- Every input, buffer, queue, and mailbox has a named limit in `crates/mo-def/defs/limits.h`.
  Compiler-input limits are diagnostics; runtime limits (stack, call depth, heap) are bug reports.
- Zero tech debt: fix root causes rather than papering over symptoms, and migrate callers then
  delete legacy code in the same wave with no vestigial compatibility shims.
- Prefer explicit sized integers (`u32`/`u64`) and compile-time size assertions on layout-sensitive
  VM and heap structs.
- Pair assertions across boundaries and test both positive space (valid inputs) and negative space
  (boundary/malformed inputs).
- Keep functions tight (~70 lines guideline) and push `if`s up, `for`s down.
- Use big-endian, units-last naming (`timeout_ms`, `size_bytes`, `max_retries`).
- Never add code comments in Rust or Mo source; delete comments when modifying code. Capture "why"
  in design memos, `promise`s, `assert`s, and commit messages.
- Keep `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets --all-features -- -D warnings`,
  `cargo test --workspace --all-targets`, `cargo test --workspace --doc`, and
  `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` clean.

## Tests

- Unit and integration tests live in `crates/*/src/*test*.rs` and `crates/*/tests/*.rs`, including
  `crates/mo-cli/tests/corpus_replay.rs` (replaying `fuzz/corpus/` seed directories) and
  `crates/mo-cli/tests/confinement_tests.rs` (verifying Linux Landlock/Seccomp/rlimit/process-group
  confinement for `Command` and upgrade compile children).
- Checker diagnostics are pinned by `tests/check/diagnostics/eNNNN` inputs with adjacent `.diag`
  expectations. Nothing regenerates them; edit by hand.
- Every code in `crates/mo-def/defs/codes.h` needs a case in `tests/errors/` (exact `mo check`
  message, see its `README.md`) or a line in `tests/errors/unit.tsv`; `ci/check_errors.py` fails
  otherwise.
- `tests/golden/` is the golden corpus: whole programs with their exact stdout, stderr and exit
  status (format in `ci/check_golden.py`). Write the expected output by hand from the reference; a
  wrong-looking result is a bug to fix, never a new expectation.
- `docs/agent-guide.md` (`mo guide`) tells agents what this build does. A change to what a `mo`
  command does, or to which forms are unfinished, updates the guide in the same PR;
  `guide_claims` in `ci/cli_guide.py` runs the guide's program and checks each claim it makes.
- `grammar/mo.y` is an instrument, not the compiler: the real parser is hand-written in
  `crates/mo-syntax/`. Bison refuses any conflict, which keeps the grammar unambiguous.

## Workflow

- Follow the live phased roadmap in `docs/ROADMAP.md` (governed by `docs/CONSTITUTION.md`) and
  satisfy the Governance Gate before implementing structural changes.
- Every test must assert observable behavior and provide real value; audit and delete redundant or
  low-value tests as you work (target >= 85% coverage).
- Every stdlib codec/parser Brick requires round-trip `promise`s plus negative-space fuzzing; every
  stateful collection Brick requires differential testing against a simple reference model.
- For milestone or high-risk changes, run cross-model adversarial review (`interrogate` — only
  run-proven findings survive) and keep an append-only decision trail (`show-me-your-work`) for
  multi-phase work.
- The PR template asks what changes, which tests prove it, and what `bash ci/check.sh rust` said.
  A one-line fix keeps each to a sentence; it still gets a test.
