# Design Memo: Phase 4 — Stdlib Audit, `*_raw` Elimination & Zero-Trust Supply Chain (Milestones `4.1`–`4.2`)

**Status:** APPROVED by Robert (Governance Gate passed; ready for implementation after Phase 3 lands).
**Authority:** Implements Decision 5 of [CONSTITUTION.md](../CONSTITUTION.md) and Phase 4 (`4.1`–`4.2`) of [ROADMAP.md](../ROADMAP.md).

---

## 1. Problem It Solves

1. **44 `*_raw` string-error & tuple-packing seams in `lib/`:** After Phase 1 deletes `DISPLAY_*` and Phase 3 deletes `NETWORK_AUTHORIZE_RELAY_RAW`, 44 `*_raw` primitives and hostops remain across [crates/mo-def/defs/prims.def](../../crates/mo-def/defs/prims.def) (22) and [crates/mo-def/defs/hostops.def](../../crates/mo-def/defs/hostops.def) (22). They return `Result(..., Text)` strings or flat tuples unpacked by string-matching wrappers in `lib/*.mo`, violating Tiger Style and Decision 5.
2. **Incomplete Brick verification bar:** Several codec/parser and stateful collection modules in `lib/` lack round-trip `promise`s, negative-space fuzzing seeds, or reference-model differential tests.
3. **Supply-chain security gaps:**
   - [crates/mo-check/src/ceilings.rs](../../crates/mo-check/src/ceilings.rs) currently treats omitted `allow = [...]` on a `mo.toml` dependency as **default-allow (unrestricted capabilities)**.
   - [crates/mo-bytecode/src/verify.rs](../../crates/mo-bytecode/src/verify.rs) does not verify per-module capability ceilings on compiled `.bc` binaries.
   - `mo diff` does not alarm when a dependency widens its capabilities.
   - `mo deps` does not explicitly lock down Git hooks / `fsmonitor` / submodules / symlink escapes.
   - Layers 2 (`mo kit`) and 3 (`mo check --recipe`) do not exist yet.

Phase 4 hardens every stdlib Brick to Tiger Style standards and completes Mo's **Four-Layer Zero-Trust Supply-Chain Ecosystem**.

---

## 2. Locked Design Choices (Ratified)

1. **Module-scoped typed enums & structs directly from `mo-prim` / `mo-host`:** Eliminate all 44 `*_raw` ops with zero string-error seams and zero global prelude bloat (`Crypto.CryptoError`, `Compress.CompressError`, `Command.CommandError`, `Regex.RegexError`, `Files.FileInfo`, `Tz.Offset`, `Json.JsonError`, etc.), plus round-trip + negative-space + differential testing across all `lib/` Bricks.
2. **Layer 2 — Offline, CI-tested embedded `kits/` (`mo kit`) + local `--from <dir>`:** Single canonical `kits/` directory (`arvo-auth`, `arvo-web`, `mcp-service`, `worker-pool`) embedded into `mo` and verified by `mo test` in CI — zero executable templates, zero remote registry, zero copy drift with `packages/arvo/`.
3. **Layer 3 — Plain `recipe.toml` + `.mo` Spec Recipes (`mo check --recipe`):** Zero new language keywords or `grammar/mo.y` changes. `recipe.toml` declares `module`, `allow` ceiling (default `[]` = pure), and required `exports`; `spec.mo` holds type witnesses, `examples`, property `promise`s, and black-box `test`s strictly outside the synthesized implementation.
4. **Layer 4 & Layer 0 — Default-deny `allow = []`, transitive ceiling intersection, bytecode `ModuleDef.capability_mask`, `mo diff` widening alarms & Git hardening:** Omitting `allow` means pure (`[]`); transitive deps intersect with parent ceilings; `mo-bytecode` verifies every `HostCall` and type against `ModuleDef.capability_mask`; `mo diff` emits `capability_widened` alarms; `mo.toml` / `mo deps` reject hooks, scripts, submodules, and escaping symlinks.

---

## 3. Architecture Overview

```mermaid
flowchart TD
    L0["Layer 0: Zero Build-Time Execution (No macros/hooks; mo.toml rejects scripts; mo deps disables git hooks/submodules/symlinks)"]
    L1["Layer 1 — Bricks (lib/): Audited stdlib, 0 *_raw ops, module-scoped typed errors, round-trip + fuzz + differential tests"]
    L2["Layer 2 — Owned Kits (mo kit): Embedded CI-tested kits/ (arvo-auth, arvo-web, mcp-service, worker-pool) + --from local dir"]
    L3["Layer 3 — Spec Recipes (mo check --recipe): recipe.toml (allow default []) + external spec.mo (signatures, promises, tests)"]
    L4["Layer 4 — Jailed Packages (mo.toml): Default-deny allow=[], transitive intersection, bytecode capability_mask, mo diff alarms"]

    L0 --> L1 --> L2 --> L3 --> L4
```

---

## 4. Detailed Plan by Milestone (2 Ordered Verified Slices)

### Milestone `4.1` — Audit All `lib/` Bricks & Eliminate All `*_raw` Seams `[GATE]`

#### Mechanism: Module-Scoped Built-In Types Across `mo-check`, `mo-core`, `formal/MoCore`, `mo-bytecode`, `mo-prim` & `mo-host`
- Follow the proven Phase 2 (`Process.*`) and Phase 3 (`HttpServer.*`) module-scoped built-in type pattern across `crates/mo-check`, `crates/mo-lower`, `crates/mo-core`, `formal/MoCore`, `crates/mo-codegen`, `crates/mo-bytecode`, `crates/mo-prim`, and `crates/mo-host` so every `prims.def` and `hostops.def` signature stays closed under Lean `MoCore/Check.lean` (`Program.types = ()`), verified for exact variant/field layout by `mo-bytecode/src/verify.rs`, and constructed directly via the bytecode `TypeTable`.
- Support both qualified access (`Crypto.CryptoError`, `Files.FileStat`) and selective imports / owning-module unqualified references (`use Crypto{CryptoError}`) in `mo-check` so existing stdlib callers remain source-compatible without global prelude pollution.

#### Exact Replacement Map (44 `*_raw` -> 0 `*_raw`)

| Contract File | Module | Deleted `*_raw` Ops | Typed Replacement |
| --- | --- | --- | --- |
| `prims.def` (8) | `Crypto` | `seal_raw`, `open_raw`, `hash_password_raw`, `verify_signature_raw`, `ed25519_public_key_raw`, `ed25519_sign_raw`, `p256_public_key_raw`, `p256_sign_raw` | `seal`, `open`, `hash_password`, `verify_signature`, `ed25519_public_key`, `ed25519_sign`, `p256_public_key`, `p256_sign` returning `Result(..., Crypto.CryptoError)` |
| `prims.def` (6) | `Compress` | `gzip_raw`, `gunzip_raw`, `deflate_raw`, `inflate_raw`, `zstd_compress_raw`, `zstd_decompress_raw` | `gzip`, `gunzip`, `deflate`, `inflate`, `zstd_compress`, `zstd_decompress` returning `Result(Bytes, Compress.CompressError)` |
| `prims.def` (4) | `Regex` | `validate_raw`, `captures_raw`, `replace_raw`, `split_raw` | `validate` (`Result(Unit, Regex.RegexError)`), `captures` (`List(List(Option(Regex.Match)))`), `replace` (`Result(Text, Regex.RegexError)`), `split` (`List(Text)`) with `Regex.RegexError` (`InvalidPattern`, `PatternTooLarge`, `OutputTooLarge`) and `Regex.Match` |
| `prims.def` (2) | `Json` | `parse_raw`, `quote_raw` | `tokenize` returning `Result(List(Json.Token), Json.JsonError)` (non-colliding `TokenNull`/`TokenBool`/`TokenNumber`/`TokenString`/`TokenArray`/`TokenObject` preserving `lib/json.mo`'s `enum Json` and `abilities.rs`); `escape_text` returning `Text` |
| `prims.def` (2) | `Tz` | `offset_raw`, `resolve_local_raw` | `at_zone` (`Option(Tz.ZonedTime)`), `resolve_local_zone` (`Option(Tz.LocalResolution)`) preserving existing `Tz.ZonedTime` and `Tz.LocalResolution` |
| `hostops.def` (12) | `Command` | `run_raw`, `run_stdin_raw`, `spawn_raw`, `spawn_stdin_raw`, `kill_raw`, `wait_raw`, `poll_output_raw`, `with_env_raw`, `allow_workspace_paths_raw`, `allow_read_path_raw`, `write_stdin_raw`, `close_stdin_raw` | Unified `run_exec` / `spawn_exec` (taking `Option(Bytes)` stdin, collapsing `*_stdin` hostops while preserving `Command.run`/`spawn`/`run_spec`/`spawn_spec`), `kill`, `wait`, `poll_output`, `with_env`, `allow_workspace_paths`, `allow_read_path`, `write_stdin`, `close_stdin` returning `Result(..., Command.CommandError)` and existing `Command.Output` / `Command.Chunk` |
| `hostops.def` (3) | `Sqlite` | `execute_raw`, `stats_raw`, `reset_stats_raw` | `execute` (`Result(Sqlite.ExecResult, SqliteError)`), `stats` (`Sqlite.QueryStats`), `reset_stats` |
| `hostops.def` (3) | `Connection` | `websocket_key_raw`, `websocket_frame_raw`, `websocket_step_raw` | `ws_handshake_key` (`Connection.WsKey`), `ws_encode_frame` (`Result(Bytes, Connection.WsError)`), `ws_decode_frame` (`Option(Connection.WsFrame)`) |
| `hostops.def` (2) | `Files` / `ReadFiles` | `Files.stat_raw`, `ReadFiles.stat_raw` | `Files.stat`, `ReadFiles.stat` returning `Result(Files.FileStat, FileError)` |
| `hostops.def` (2) | `Network` | `fake_scripted_raw`, `recorded_calls_raw` | `Network.fake_scripted_exchanges` (`List(Network.ScriptedExchange)` with `Network.ScriptedReply`: `ReplyBytes`/`ReplyFail`/`ReplyTruncateAfter`), `Network.recorded_calls` (`List(Network.RecordedCall)`) |

#### Tiger Style Brick Audit Bar Across All `lib/*.mo`
- **Codec & parser Bricks** (`Json`, `Csv`, `Toml`, `Url`, `Base64`, `Ndjson`, `Compress`, `Uuid`, `Date`, `Time`, `Tz`, `Regex`): add round-trip `promise`s + negative-space boundary/malformed corpus seeds in `fuzz/corpus/` replayed by `crates/mo-cli/tests/corpus_replay.rs`.
- **Stateful collection Bricks** (`BTreeMap`, `PriorityQueue`, `Set`, `Map`, `BytesBuilder`): add differential tests comparing randomized operation sequences against simple linear reference models.
- **Zero comments & dead-code cleanup:** remove any unused internal helpers left over once `*_raw` string parsers are deleted; sync `docs/design/library.md`, `formal/MoCore/Prim.lean`, `formal/TEXT.md`, and `docs/reference/README.md`.

---

### Milestone `4.2` — Owned Kits (`mo kit`), Spec Recipes (`mo check --recipe`) & Capability-Jailed `mo.toml` `[GATE]`

#### 1. Layer 0 — Zero Build-Time Execution Enforcement
- **`mo.toml` parser (`crates/mo-check/src/load.rs`):** Explicitly reject unknown or script-like keys (`build`, `hooks`, `scripts`, `postinstall`, `preinstall`, `macros`) with a dedicated Layer 0 diagnostic explaining Mo permits zero build-time code execution.
- **`mo deps` Git hardening (`crates/mo-cli/src/deps_cmd.rs`):**
  - Pass `-c core.hooksPath=/dev/null -c core.fsmonitor=false -c submodule.recurse=false -c protocol.file.allow=user` (strictly disallow hooks, fsmonitor, and recursive submodules) on every `git` invocation.
  - Validate the vendored tree after extraction: reject any symlink whose target escapes the package root, and enforce `MO_LIMIT_PACKAGE_FILES` and `MO_LIMIT_PACKAGE_SIZE` strictly before computing `tree_sha256`.

#### 2. Layer 2 — Owned Kits (`mo kit`)
- **Single canonical directory `kits/` in repo root** (replacing duplicate `packages/arvo/` copies so there is one tested source of truth; `examples/arvo-starter/` dogfoods the owned files):
  - `kits/arvo-auth/` — `cookie.mo`, `csrf.mo`, `session.mo`, `auth.mo`, `audit.mo`, `kit.toml`.
  - `kits/arvo-web/` — `inertia.mo`, `flash.mo`, `form.mo`, `changeset.mo`, `migrations.mo`, `web-test.mo`, `kit.toml`.
  - `kits/mcp-service/` — `main.mo`, `kit.toml` (`durable actor` + bearer-auth pure-Mo `Mcp.server`).
  - `kits/worker-pool/` — `jobs.mo`, `worker.mo`, `kit.toml` (supervised Phase 2 worker pool + durable SQLite `Jobs`).
- **Embedded via `crates/mo-cli/build.rs`** (plain static files only — zero executable templates).
- **CLI (`crates/mo-cli/src/kit_cmd.rs`):**
  - `mo kit list [--json]`
  - `mo kit show <name> [--json]`
  - `mo kit add <name> [--dir <path>] [--dry-run] [--force]`
  - `mo kit add --from <local-dir> [--dir <path>] [--dry-run] [--force]`
- Every kit in `kits/` is compiled and tested via `mo test` in `ci/check.sh`.

#### 3. Layer 3 — Spec Recipes (`mo check --recipe`)
- **Format (zero new language syntax):**
  - `recipe.toml`:
    ```toml
    [recipe]
    name = "slugify"
    module = "Slugify"
    allow = []
    exports = ["slugify", "slugify_with", "Options"]
    spec = "spec.mo"
    ```
  - `spec.mo`: ordinary `.mo` module (`use Slugify`) containing compile-time signature witnesses, wrapper functions with property `promise` blocks (fuzzed automatically by `mo-test`), `examples`, and black-box `test`s.
- **Execution (`mo check --recipe <recipe-dir-or-toml> <impl.mo> [--json]`):**
  1. Loads `recipe.toml` (`allow` defaults strictly to `[]` if omitted).
  2. Typechecks `<impl.mo>` under the recipe's `allow` ceiling via `ceilings.rs` and verifies every name in `exports` is exposed by `module`.
  3. Typechecks `spec.mo` against `<impl.mo>` (enforcing exact function & type signatures).
  4. Executes all `examples`, property `promise`s, and `test`s in `spec.mo` (and `<impl.mo>`) via `mo-test`.
- **Reference recipes in `recipes/`** (`slugify`, `lru-cache`), CI-tested on both passing implementations and negative failure cases (widened capability, missing export, signature mismatch, failing promise).

#### 4. Layer 4 — Capability-Jailed `mo.toml`, Bytecode Verification & `mo diff` Alarms
- **Default-deny & transitive intersection (`crates/mo-check/src/{load,ceilings}.rs`):**
  - Change `LoadedPackage.allow` from `Option<Vec<String>>` (where `None` bypassed checks!) to explicit `Vec<String>` for all dependencies (`pkg_idx > 0`), defaulting to `[]` (pure computation only) whenever `allow` is omitted in `mo.toml`.
  - Compute transitive effective ceilings during graph loading: `effective(child) = effective(parent) ∩ declared(child)`. If a package is reached via multiple dependency paths, take the intersection across paths unless explicitly granted by the root `mo.toml`.
- **Bytecode verifier defense-in-depth (`crates/mo-bytecode/src/{lib,verify}.rs`, `crates/mo-codegen/`):**
  - Add `capability_mask: u64` to `ModuleDef` (bit per `Capability`; `u64::MAX` for root/stdlib modules; exact effective ceiling bitmask for dependency modules) and bump `BYTECODE_MINOR` (`4 -> 5`).
  - `mo-bytecode/src/verify.rs` checks every function in every module: parameter types, capture types, register types, and every `HostCall` target must be permitted by `modules[fn.module].capability_mask`.
- **`mo diff` widening alarms (`crates/mo-upgrade`):**
  - Record per-dependency effective capability ceilings in `mo diff` snapshots.
  - Emit a structured **`capability_widened`** alarm (text summary + `--json` array) whenever a new non-pure dependency is added or any existing dependency gains a capability (e.g., `[] -> ["Network"]`, `["ReadFiles"] -> ["Files"]`).

---

## 5. Tradeoffs & Alternatives Considered

| Choice | Chosen Approach | Alternative Considered | Why Chosen Wins |
| --- | --- | --- | --- |
| Typed `*_raw` replacements | Module-scoped stdlib types (`Crypto.CryptoError`, etc.) constructed directly via `TypeTable` | Global prelude built-ins OR cosmetic `%`-renaming with `Text` errors | Eliminates every string-error seam cleanly without polluting the global namespace with 15+ domain types. |
| Layer 2 Kit distribution | Offline embedded `kits/` (CI-tested) + `--from <local-dir>`, replacing duplicate `packages/arvo/` | Remote Git/URL kit registry OR empty stub templates | Zero network/template attack surface, single canonical source for Arvo modules, and kits actually provide high-value audited auth/web/worker code. |
| Layer 3 Spec Recipes | `recipe.toml` + plain `.mo` `spec.mo` (`mo check --recipe`) | New `recipe ... end` syntax in `grammar/mo.y` | Zero new keywords/grammar complexity; reuses 100% of `mo-check`, `ceilings.rs`, and `mo-test`'s property `promise` engine. |
| Omitted `allow` in `mo.toml` | Default-deny (`allow = []`, pure only) | Mandatory parse error if `allow` omitted | Frictionless for pure utility libraries while guaranteeing zero accidental ambient authority; any real capability stands out in PRs and `mo diff`. |
| Ceiling verification | Frontend (`mo-check`) + bytecode (`ModuleDef.capability_mask` in `mo-bytecode`) + `mo diff` | Frontend `mo-check` only | True defense-in-depth verifying precompiled `.bc` artifacts as required by Roadmap `4.2`. |

---

## 6. Verification & Exit Gates

- **Milestone `4.1` Exit Gate:**
  - `rg "_raw" crates/mo-def/defs/{prims,hostops}.def` returns **0 matches**.
  - Positive + negative unit tests for every replaced primitive and hostop (`Crypto`, `Compress`, `Command`, `Regex`, `Json`, `Tz`, `Sqlite`, `Files`/`ReadFiles`, `Network`, `Connection`).
  - Round-trip `promise`s + negative-space fuzz seeds pass in `corpus_replay` for every codec/parser Brick; differential tests pass for every stateful collection Brick.
  - `sh ci/library_map.sh`, `cargo test --workspace --all-targets`, `mo test` across all stdlib suites, and `bash ci/check.sh rust drivers static` pass with `>= 85%` coverage on changed crates.
- **Milestone `4.2` Exit Gate:**
  - **Layer 0 tests:** `mo.toml` with `build`/`hooks`/`scripts` keys fails check; `mo deps` rejects a test repo with escaping symlinks and never executes git hooks.
  - **Layer 2 tests:** `mo kit list`, `mo kit show`, `mo kit add` (including `--dry-run`, overwrite refusal, `--from <dir>`) pass, and every kit under `kits/` passes `mo test` cleanly.
  - **Layer 3 tests:** `mo check --recipe` passes valid reference implementations (`recipes/slugify`, `recipes/lru-cache`) and fails on (a) missing export, (b) wrong signature, (c) unauthorized capability (`Network`/`Files`), and (d) violated `promise` / `test`.
  - **Layer 4 tests:** Negative tests prove (a) a dependency omitting `allow` fails if it touches ANY capability, (b) a transitive dependency cannot exceed its parent's `allow`, (c) hand-crafted `.bc` bytecode violating `ModuleDef.capability_mask` is rejected by `mo-bytecode/src/verify.rs`, and (d) `mo diff` emits a `capability_widened` alarm in text and `--json` when a dependency gains a capability.
  - `bash ci/check.sh rust drivers static` passes cleanly.
