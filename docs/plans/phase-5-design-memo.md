# Design Memo: Phase 5 — Deterministic Verification Suite (`pstack` in Mo, Milestones `5.1`–`5.4`)

**Status:** APPROVED by Robert (Governance Gate passed; ready for implementation after Phase 4 lands).
**Authority:** Implements Decision 6 of [CONSTITUTION.md](../CONSTITUTION.md) and Phase 5 (`5.1`–`5.4`) of [ROADMAP.md](../ROADMAP.md).

---

## 1. Problem It Solves

Today Mo has strong standalone verification building blocks (`examples`, `promise` with `allows`/`forbids` vacuity checks, `mo test --mutants`, and old-contract splicing in `mo diff`), yet five high-leverage verification failure modes still depend on human vigilance or markdown checklists:
1. **State-machine bugs hide in call/timer interleavings:** No bounded model checker runs directly on compiled `actor` / `durable actor` bytecode to produce a human-scannable statechart and shortest real counterexample.
2. **Silent spec-weakening slips past `mo diff`:** Deleting a `promise`, deleting a `forbids` anchor, relaxing a `promise` predicate in place, breaking a `Json.schema[T]()` wire type, or skipping durable migration rehearsal does not raise a hard alarm exit code, and `mo test` has no tamper-evident `--receipt` summary.
3. **Benchmarks lie easily:** Debug builds, dead-code elimination, silent error returns, altered outputs, and cherry-picked noisy runs are not blocked by a standard `mo bench` harness.
4. **Slow mutation runs & leaky white-box tests:** Running `--mutants` across an entire program is slow for tight edit loops, and inline `test` blocks can couple tightly to private helpers and opaque type fields.

Phase 5 compiles all five practices into deterministic `mo` CLI and compiler primitives — with **zero new grammar keywords**.

---

## 2. Locked Design Choices (Ratified)

1. **`mo statechart` (`5.1`):** Exact-state BFS directly on compiled actor bytecode (using deterministic `mo-heap::saved` state encoding) for shortest real-code `promise` counterexamples and `--to-test` regression export, paired with automatic structural-shape Mermaid `stateDiagram-v2` projection (plus optional `--view Module.fn`). Zero new syntax.
2. **`mo diff` Trust Receipt & `mo test --receipt` (`5.2`):** Six deterministic Trust Receipt alarms (`spec_deleted`, `spec_relaxed` via testing OLD `forbids` against edited NEW `promise` predicates, `wire_schema_breaking`, `capability_widened`, `public_api_breaking`, `migration_unverified` with auto `mo rehearse`) returning dedicated **`exit 3`** (overrideable only via `--allow-alarms`), plus machine-generated `mo test --receipt [--json]`.
3. **Anti-lying `mo bench` (`5.3`):** Zero-syntax discovery of `fn bench_*() : T` functions requiring a non-`Unit` return value (structural anti-DCE sink + `A/B` output-equality check + zero-error check), release-only enforcement (`exit 2` on debug builds), alternating `A/B` trials (`>= 5` enforced), non-overlapping `[min..max]` range verdicts (`inconclusive` on overlap), and deterministic VM instruction / heap allocation / Perceus RC-reuse counters.
4. **Black-box boundary modules, `--mutants --changed` & VOPR `--chaos` (`5.4`):** External `*_test.mo` boundary modules (underscore suffix only, avoiding collision with kebab-case `web-test.mo` and frozen `bench/v0/*/*-test.mo`) enforced by Mo's existing `expose`/opaque-type visibility (zero new syntax), git-diff-scoped `mo test --mutants --changed [REF]` intersecting modified lines with `CheckedFunction` spans, and VOPR `--sim --chaos` crash/duplicate-delivery/out-of-order/timer-storm presets built on `SimConfig` and wired into `--receipt`.

---

## 3. Architecture Overview

```mermaid
flowchart LR
    Code["Mo Source & Actors"] --> SC["mo statechart (BFS on Actor Bytecode -> Mermaid + --to-test)"]
    Code --> Diff["mo diff (6 Alarms, exit 3, Old-forbids vs New-promise, Auto mo rehearse)"]
    Code --> Bench["mo bench (Release-Only, Alternating A/B >= 5, Anti-DCE Sink, VM/RC Counters)"]
    Code --> Test["mo test (*_test.mo Black-Box, --mutants --changed, --sim --chaos)"]
    Test --> Receipt["mo test --receipt (SHA-256, Exact Counts, Vacuity, VOPR Seed, Kill Rate)"]
    Diff --> Gate["Deterministic Verification Gate"]
    SC --> Gate
    Bench --> Gate
    Receipt --> Gate
```

---

## 4. Detailed Plan by Milestone (4 Ordered Verified Slices)

### Milestone `5.1` — `mo statechart` on Real Mo Actors `[GATE]`

- **CLI (`crates/mo-cli`, new exploration module `crates/mo-test/src/statechart.rs`):**
  - `mo statechart FILE [--actor NAME] [--view Module.fn] [--max-states N] [--max-depth N] [--to-test PATH] [--json]`
- **Named limits (`crates/mo-def/defs/limits.h`):**
  - `MO_LIMIT_STATECHART_STATES = 512` (ceiling `MO_LIMIT_STATECHART_MAX_STATES = 4096`)
  - `MO_LIMIT_STATECHART_DEPTH = 8` (ceiling `MO_LIMIT_STATECHART_MAX_DEPTH = 32`)
  - `MO_LIMIT_STATECHART_INPUTS_PER_CALL = 8`
- **Algorithm:**
  1. Compiles `FILE` and locates the target `actor` / `durable actor` (auto-selected when unique, or named by `--actor`).
  2. Runs deterministic BFS from the actor's initial state:
     - Deduplicates exact states by canonical `mo-heap::saved::encode_value` bytes.
     - Generates up to `MO_LIMIT_STATECHART_INPUTS_PER_CALL` small-domain arguments per `calls` handler via `mo-test/src/inputs/`, plus fires every `every` timer advancing deterministic virtual time.
     - Executes the real compiled bytecode handler and checks every `promise` and `promise on <call>` on each transition.
  3. On the first violated `promise` (guaranteed shortest path by BFS): records exact sequence of `(call_or_timer, encoded_args, timestamp, reply, violated_promise)` and exits non-zero unless `--allow-violations` is passed.
  4. **Projection for Mermaid `stateDiagram-v2`:**
     - Default structural projection groups concrete states by enum tags + boolean flags + collection size buckets (`0 | 1 | >1`).
     - Optional `--view Module.label_fn` runs a verified pure `fn(State) : Text` function on each concrete state to produce custom diagram node names.
     - Annotates exact explored counts (`states`, `transitions`, `truncated?`) and highlights violated nodes.
  5. **`--to-test PATH`:** Emits a self-contained runnable Mo `test "..."` block replaying the shortest failing sequence via `Simulation` / actor calls.

---

### Milestone `5.2` — `mo diff` Spec-Weakening Alarm, Auto-Rehearse & `mo test --receipt`

- **Upgraded `mo diff [OLD] NEW [--data DIR] [--migrate Module.fn] [--allow-alarms] [--json]` (`crates/mo-upgrade/src/diff.rs`):**
  - **Six structured alarms** (in both text output and `--json` `"alarms": [...]`):
    1. `spec_deleted`: removed `promise`, `allows`/`forbids` anchor, `example`, or `test`.
    2. `spec_relaxed`: modified `promise` predicate — executes OLD `forbids` anchors directly against the NEW `promise` predicate to prove whether previously forbidden values are now accepted, and reports every predicate edit explicitly.
    3. `wire_schema_breaking`: diffs `Json.schema[T]()` across exposed `Json`-capable types (flagging removed required properties, renamed `as "wire_name"` fields, narrowed types, or removed enum cases).
    4. `capability_widened`: flags widened root capabilities or widened dependency `allow = [...]` ceilings (integrating Phase 4 `4.2`).
    5. `public_api_breaking`: removed or incompatibly changed `expose`d functions, types, or actor call signatures.
    6. `migration_unverified`: when `migration_required` is true on a `durable actor`, automatically runs migration rehearsal (`mo_service::upgrade::run_migration_state`) with `--migrate Module.fn` against `--data DIR` (or a synthetic durable store snapshot seeded from OLD's initial/recovery states when `--data` is omitted) and alarms if `--migrate` is omitted or migration fails.
  - **Exit codes:** `0` clean, `1` compile/contract failure, `2` usage error, `3` Trust Receipt alarm triggered (unless `--allow-alarms` passed). Update `ci/cli_intent.py`, `docs/reference/README.md`, and `docs/agent-operations.md` in the same wave for the `exit 3` alarm contract.
- **Machine-generated `mo test --receipt [--json]` (`crates/mo-test/src/render.rs`):**
  - Emits a concise, deterministic Trust Receipt containing:
    - Target file(s) and canonical source SHA-256.
    - Counts (`passed / total`) for `examples`, `promise`s, `allows`/`forbids` anchors, white-box `test`s, and black-box `*_test.mo` tests.
    - Vacuity warnings count.
    - VOPR `--sim` seed + injected crashes / duplicate deliveries / reordered messages (when `--sim` ran).
    - `--mutants` killed / survived / kill-rate % and scope (`all` vs `changed`) (when `--mutants` ran).
    - Overall `PASS` / `FAIL` verdict.

---

### Milestone `5.3` — Anti-Lying `mo bench`

- **VM & Heap counters (`crates/mo-heap/src/lib.rs`, `crates/mo-vm/src/lib.rs`):**
  - Add 3 `u64` counters on `Heap`: `alloc_count`, `reuse_hits`, `reuse_misses` (alongside existing `HeapBudget` peak bytes and `Process` `steps_used` instruction count).
  - Compile-time size assertion preserved on layout-sensitive heap/VM structs; counters are lightweight `u64` increments with zero allocation.
- **Named limits (`crates/mo-def/defs/limits.h`):**
  - `MO_LIMIT_BENCH_MIN_TRIALS = 5`
  - `MO_LIMIT_BENCH_MAX_TRIALS = 200`
  - `MO_LIMIT_BENCH_WARMUP = 2`
- **CLI (`mo bench FILE [FILE_B] [--compare fn_a:fn_b] [--trials N] [--warmup N] [--json]`):**
  - **Release-only guard:** Refuses to run in debug builds (`#[cfg(debug_assertions)]` -> `exit 2`; `--allow-debug` reserved strictly for Rust test self-checks).
  - **Discovery:** Finds zero-arg `fn bench_*() : T` functions; rejects any `bench_*` returning `Unit` (compile-level anti-DCE contract).
  - **Execution:**
    - Runs warmup rounds, then **alternating `A, B, A, B, ...`** trials (`trials >= 5` enforced).
    - Passes every return value through `std::hint::black_box` and verifies `steps_used > 0`.
    - Fails hard on any `Error(_)` return or VM defect.
    - In `A/B` mode (`FILE_A FILE_B` or `--compare a:b`), asserts **exact value equality `output(A) == output(B)`** on every trial.
  - **Reporting & anti-lying verdict:**
    - Prints median + `[min..max]` wall-clock range AND deterministic `vm_instructions`, `heap_allocs`, `heap_peak_bytes`, `rc_reuse_hits`, `rc_reuse_misses`.
    - Verdict is `faster` or `slower` **only** when `[min_A..max_A]` and `[min_B..max_B]` do not overlap; otherwise reports **`inconclusive (overlapping ranges)`**.

---

### Milestone `5.4` — Black-Box Boundary Tests, Diff-Scoped `--mutants --changed` & VOPR `--chaos`

1. **External Black-Box Boundary Modules (`*_test.mo`):**
   - Zero new language syntax. Any file ending in `_test.mo` (underscore suffix only — avoiding collision with kebab-case modules like `kits/arvo-web/web-test.mo` and frozen `bench/v0/*/*-test.mo`) is checked as a **test-only boundary module** (`crates/mo-check/src/load.rs`):
     - Cannot define `main` and cannot be imported by non-test modules (reinforced automatically by Mo's kebab-case `use` resolution).
     - Automatically restricted by Mo's existing `expose` and opaque-type visibility rules to public APIs of imported modules and fake capabilities only.
   - `mo test` automatically discovers adjacent `*_test.mo` modules (supports `--black-box` to run boundary tests only) and reports black-box vs white-box counts in `--receipt`.
2. **Diff-Scoped Mutation Testing (`mo test --mutants --changed [--base REF]`):**
   - Invokes `git diff --unified=0 <REF>` (default `HEAD`, including working tree & staged changes) using hardened read-only git flags (`-c core.hooksPath=/dev/null`).
   - Maps modified line ranges to `CheckedFunction` source spans in [crates/mo-test/src/mutants.rs](../../crates/mo-test/src/mutants.rs), enumerating and running mutants **only** inside touched functions so mutant verification completes in seconds per edit.
3. **VOPR `--sim --chaos` Preset (`mo test --sim --chaos --seed N`):**
   - Builds directly on existing `SimConfig` (`enable_jitter`, `enable_reorder`, `enable_timer_storms`, `duplicate_rate_pct`, `crash_rate_pct`, `active_faults` in `crates/mo-vm/src/scheduler/sim.rs`) to activate the combined fault-injection preset:
     - Random process crash at message boundaries (`ExitReason::SimulatedCrash`).
     - Duplicate message delivery (verifying idempotency invariants on workers/actors).
     - Out-of-order delivery across independent senders and timer bursts.
   - Shrinks any failing run to the minimal reproducing message/fault trace (using existing `mo-test/src/inputs/shrink.rs` delta-reduction style) and reports exact seed + fault counts in `--receipt`.

---

## 5. Tradeoffs & Alternatives Considered

| Choice | Chosen Approach | Alternative Considered | Why Chosen Wins |
| --- | --- | --- | --- |
| `mo statechart` nodes | Exact-state BFS for verification + structural-shape projection (plus `--view fn`) for Mermaid | Raw concrete state nodes OR new `statechart` actor DSL | Prevents spaghetti diagrams on real actors (`task-queue`) while keeping exact BFS shortest counterexamples and zero new syntax. |
| `mo diff` alarms | Dedicated `exit 3` + OLD `forbids` tested against edited NEW `promise`s + auto `mo rehearse` | Exit-0 advisory warnings OR deletion-count check only | Prevents agents and CI from ignoring weakened promises, deleted tests, or broken migrations. |
| `mo bench` authoring | Zero-syntax `fn bench_*() : T` requiring non-`Unit` return value | New `bench "name" ... end` grammar block | Enforces anti-DCE sink and `A/B` output-equality structurally at the type level with zero grammar bloat. |
| Black-box tests | External `*_test.mo` modules (Go/Rust underscore convention) | Inline `test public` grammar keyword OR `*-test.mo` | Zero new syntax, zero collision with `web-test.mo` / frozen `bench/v0/*-test.mo`, and 100% airtight enforcement via kebab-case `use` + existing `expose` rules. |

---

## 6. Verification & Exit Gates

- **Milestone `5.1` Exit Gate:**
  - `mo statechart` verified on `services/task-queue/main.mo` (`durable actor TaskQueue`), in-process `actor`s, and intentionally broken actors (proving shortest real-code counterexample detection, Mermaid `stateDiagram-v2` rendering, `--view` custom projection, and runnable `--to-test` export).
- **Milestone `5.2` Exit Gate:**
  - Integration tests prove all 6 `mo diff` alarms trigger `exit 3`: deleted `promise`, deleted `forbids`, relaxed `promise` (caught by OLD `forbids`), deleted `example`/`test`, breaking `Json.schema[T]()` edit, widened capability, and failing/missing durable migration rehearsal (and `--migrate Module.fn` clears `migration_unverified` when valid).
  - `mo test --receipt` and `--receipt --json` verified for exact deterministic counts and SHA-256 integrity.
- **Milestone `5.3` Exit Gate:**
  - Integration tests prove `mo bench` fails on debug builds (without `--allow-debug`), rejects `Unit`-returning or `< 5`-trial benches, fails on `Error(_)` returns or `A/B` output mismatch, reports `inconclusive` on overlapping ranges, and emits accurate deterministic `vm_instructions` / `heap_allocs` / `rc_reuse_hits` counts.
- **Milestone `5.4` Exit Gate:**
  - Negative compile tests confirm `*_test.mo` cannot call private functions, cannot construct/read opaque types, cannot define `main`, and cannot be imported by production modules.
  - Integration tests verify `mo test --mutants --changed` mutates only modified functions and kills unasserted mutations in seconds.
  - VOPR `--sim --chaos --seed N` tests prove deterministic crash + duplicate-delivery detection and minimal trace shrinking, reproducible across repeated runs with the same seed, and wired into `--receipt`.
  - `bash ci/check.sh rust drivers static` passes with `>= 85%` coverage on new/changed crates.
