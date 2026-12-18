# Mo Sandbox Properties

What the Mo toolchain guarantees about a program it loads and runs, where each guarantee is enforced, what evidence backs it, and what is explicitly outside scope. Following Wasmtime's security documentation style, every claim is stated as a numbered property with concrete enforcement points, evidence, and gaps.

This document summarizes security guarantees enforced by `crates/mo-bytecode/`, `crates/mo-vm/`, `crates/mo-host/`, `crates/mo-service/`, and `crates/mo-cli/src/sandbox_exec.rs`. Where prose and code disagree, the code wins.

---

## Threat model

The untrusted input is a **bytecode file** (`.bc`, whether compiled locally or uploaded as a service upgrade) and the **Mo program it encodes**. The runtime must prevent a loaded program from:

1. reading or corrupting memory outside its isolated VM heap;
2. reaching the outside world except through capabilities explicitly granted to it; or
3. exceeding its configured stack, call-depth, heap, or work budgets.

**Trusted computing base (TCB):** The pure-Rust runtime crates—`mo-def`, `mo-bytecode`, `mo-heap`, `mo-prim`, `mo-host`, `mo-vm`, `mo-service`, and (when the `jit` feature is enabled) `mo-jit`—plus the Rust standard library and their audited third-party dependencies (`cranelift-*`, `rustls`/`ring`, RustCrypto `sha2`/`hmac`/`aes-gcm`/`scrypt`/`subtle`, `rustix`, `landlock`, `seccompiler`, and bundled SQLite via `rusqlite`). All 17 non-JIT crates in `crates/` enforce `#![forbid(unsafe_code)]`, while `mo-jit` quarantines its two `unsafe` blocks (native entry and executable memory reclamation) plus `JITMemoryProvider::free_memory` to its 80-line `trampoline.rs` with zero OpenSSL and zero system `libsqlite3` dynamic linkage (audited in `ci/check_rust_frontend.py --audit-only`).

The compiler front end (`mo-syntax`, `mo-check`, `mo-lower`, `mo-core`, `mo-codegen`) is **not** trusted by the VM for memory or capability safety: `mo-vm` never sees source or Core, and `mo-bytecode` verifies every loaded image regardless of what produced it.

**Out of scope:** A compromised host operating system, concurrent external processes mutating directories during path lookup (P8), hardware faults, and timing or microarchitectural side channels.

---

## Evidence kinds

| Evidence | What it is | How it runs |
| --- | --- | --- |
| **Safe Rust (`#![forbid(unsafe_code)]`)** | Compiler-enforced memory safety across all 17 non-JIT workspace crates (with `mo-jit` confining two `unsafe` blocks to its 80-line `trampoline.rs`); linkage audit forbids OpenSSL and system `libsqlite3`. | Every `cargo build` and `bash ci/check.sh rust` |
| **Load-time verifier** | `crates/mo-bytecode/src/{read,validate,verify}.rs`: refuses malformed, ill-typed, ownership-invalid, or spec-leaking bytecode before execution. | Every image load |
| **Workspace tests & fuzzing** | Rust unit and integration tests across `crates/*/src/*` and `crates/*/tests/*`, including rewired `fuzz/corpus/` replay (`corpus_replay.rs`), Linux Landlock/Seccomp/rlimit child confinement tests (`confinement_tests.rs`), and `MO_FUZZ_SCALE`/`MO_FUZZ_SEED` deterministic mutation/structure-aware fuzzers (`mo-syntax`, `mo-bytecode`, `mo-vm`, `wire_fuzz_tests.rs`, `stdlib_fuzz_tests.rs`). | `bash ci/check.sh rust` (PR CI + nightly `MO_FUZZ_SCALE=10`) |
| **Black-box drivers & static checks** | End-to-end tests of CLI, Unicode 16 (`check_unicode16.py`), codegen (`check_codegen.py --mo-fe`), decimal VM parity (`check_vm.py --mo-fe-decimals`), Bison-vs-`mo-syntax` grammar parity (`check_rust_frontend.py --grammar-only`), host confinement, live HTTP/TLS, SQLite, Command, services, upgrades, fetch, offline replay, and SIGKILL recovery. | `bash ci/check.sh static drivers` (targeted smoke on PR CI) |
| **Lean 4 formal proofs** | Mechanized type-safety proofs over pure sequential Mo Core + 28 modeled I/O ops (`formal/MoCore/`), standalone saved-value/verdict models (`Saved.lean`, `Verdict.lean`), Rust-vs-Lean Core differential tests, and a full-environment `Lean.collectAxioms` audit (`ci/check_lean_axioms.sh`) covering all 44 `MoCore` modules with two planted-`sorry` negative controls. | `bash ci/check.sh lean` |
| **TLA+ models** | Finite state-machine models of export generations, failure capture, single-actor swaps, and 2-worker process supervision with `CodeServer` two-version hot swap, `CHECK_DEADLOCK TRUE`, and 21 negative controls (`models/`). | `bash ci/check.sh models` |

---

## Properties

### P1. A loaded file is well formed

*Every accepted bytecode image has every section count, table index, string offset, and constant within declared bounds (`crates/mo-def/defs/limits.h`), valid UTF-8 strings, and well-formed types and layouts.*

- **Enforced by:** `crates/mo-bytecode/src/read.rs` and `validate.rs`. Refusals report a specific error and byte offset.
- **Evidence:** `crates/mo-bytecode` unit tests, binary/text round-trip tests, and corpus fuzz tests (`fuzz/corpus/`).
- **Not covered:** Bounded corpus fuzzing does not formally prove reader completeness.

### P2. Every operand has the static type its instruction requires

*No register is read at a mismatched type, and no field, choice case, layout, primitive, or host operation index is out of range.*

- **Enforced by:** `crates/mo-bytecode/src/verify.rs` checking every instruction against `crates/mo-def/defs/{opcodes.def,prims.def,hostops.def}` and runtime type layouts.
- **Evidence:** `crates/mo-bytecode` verifier tests, `crates/mo-vm` tests (including `fuzz_tests.rs`), and Lean 4 Core type-safety proofs (`formal/MoCore/Theorems.lean`) paired with differential runs (`ci/check.sh lean`).
- **Not covered:** Type-checking rules in `mo-bytecode` are tested and fuzzed rather than mechanically proved in Lean against the bytecode semantics.

### P3. Memory use is safe and reference counts balance

*A verified program frees every owned reference exactly once, never reads an undefined or moved register, never double-frees or leaks at return, and cannot corrupt host memory.*

- **Enforced by:**
  1. `#![forbid(unsafe_code)]` across the entire `mo-heap` / `mo-vm` / `mo-prim` / `mo-host` runtime—preventing raw-pointer UAF, buffer overflows, and memory corruption by construction.
  2. Ownership dataflow verification in `crates/mo-bytecode/src/verify.rs`: tracks `Undefined`, `Value`, `Owned`, `Borrowed`, and reuse-token states across every block join and requires zero owned registers on `RET` and tail calls (`STOP`/`FAIL` discard the process heap whole).
- **Evidence:** `crates/mo-bytecode` ownership verification tests, `crates/mo-heap` and `crates/mo-vm` Perceus reuse and leak-check tests (`fuzz_tests.rs`), and `ci/check.sh drivers`.
- **Not covered:** Logic bugs in reference-count accounting can still manifest as safe runtime panics or budget errors rather than memory unsafety.

### P4. Control flow stays inside the function

*Every `JUMP`, `BRANCH`, and `SWITCH` targets the start of an instruction within the same function; no path falls off the end; unreachable instructions are rejected.*

- **Enforced by:** `crates/mo-bytecode/src/{validate.rs,verify.rs}`.
- **Evidence:** `crates/mo-bytecode` CFG verification tests and `crates/mo-vm` fuzz tests.
- **Not covered:** Infinite loops are permitted by the verifier (see P9 for work bounds).

### P5. Verification is bounded in time and memory

*The verifier rejects pathological inputs that exceed verification work or scratch-memory ceilings rather than exhausting host CPU or RAM.*

- **Enforced by:** Named ceilings in `crates/mo-def/defs/limits.h` (`MO_LIMIT_FUNCTION_REGISTER_BLOCKS`, `MO_LIMIT_VERIFY_WORK_PER_WORD`, `MO_LIMIT_VERIFY_BYTES_PER_WORD`), explicit worklists (no unbounded recursion), and work-budgeted linear fixpoints across ability tables, initialization ranks, `compute_type_capability_masks`, `verify_module_capabilities` (including `verify_closure_capability_flow`), and flat-indexed `stored_closure_captures` in `crates/mo-bytecode/src/verify.rs`.
- **Evidence:** Verifier scaling regression tests in `crates/mo-bytecode` (`reject_verifier_limits_register_blocks_and_work_budget`, `linear_verifier_fixpoints_handle_large_reverse_chains_quickly`) and `fuzz/corpus/`.
- **Not covered:** Verification work budgets scale linearly with bytecode size (`MO_LIMIT_VERIFY_WORK_PER_WORD`); pathological graphs exceeding the work ceiling are rejected cleanly with a limit error rather than exhausting CPU.

### P6. Globals are initialized once in dependency order

*Every global has exactly one initializer function, no initializer reads an uninitialized global through direct calls, and non-init code never calls an `init` function.*

- **Enforced by:** Global rank summaries in `crates/mo-bytecode/src/verify.rs` and single-assignment initialization in `crates/mo-vm`.
- **Evidence:** `crates/mo-bytecode` and `crates/mo-vm` tests.
- **Not covered:** Indirect reads through higher-order closures are not statically ranked by the verifier; `mo-vm` retains a runtime guard that stops cleanly on an uninitialized global read.

### P7. The outside world is reachable only through explicit capabilities

*A program can perform I/O, networking, database access, randomness, clock reads, or subprocess execution only through capability values passed to it; production code can never invoke spec code or forge fake capabilities.*

- **Enforced by:**
  - All host effects dispatch exclusively through `HOST` instructions (`crates/mo-def/defs/hostops.def`) on capability handles instantiated by `mo-cli`/`mo-service` for `main` declarations.
  - `crates/mo-bytecode/src/verify.rs` forbids non-spec functions from calling, tail-calling, or capturing spec functions, fake capability constructors, `printed`/`printed_errors`, or `fail`.
  - Narrowing operations (`Files.within`, `ReadFiles.within`, `Files.read_only`, `Network.allow_hosts`, `HttpServer.allow_bind`, `Command.within`, `Command.allow_programs`) are strictly monotonic; `Network.allow_hosts` isolates the narrowed capability into a fresh `ConnectionPool` and validates every canonicalized resolved `SocketAddr` (blocking loopback, RFC1918, CGNAT, link-local/metadata `169.254.169.254`, ULA, IPv4-mapped IPv6, NAT64, 6to4, and Teredo on both unnarrowed `Network` and DNS rebinding, permitting a non-global IP only when explicitly named as a literal IP or `"localhost"` in `allow_hosts`); `Command.run`, `Command.spawn`, and `Command.start` fail closed if OS confinement is unavailable; confined `Command` denies network access by default, while `Command.allow_loopback(net)` requires a `Network` capability whose allowlist permits loopback (`127.0.0.1`, `localhost`, or `::1`). On Linux it denies `socket(AF_UNIX, ...)` filesystem/abstract Unix sockets, datagram socketpairs, UDP/raw/`AF_NETLINK`/`AF_PACKET` sockets, and TCP connects to ports not listening on loopback at child start (Unix stream socketpairs remain permitted).
  - `Connection`, `Sqlite.Database`, `Files.File`, `Command.Process`, and all six `HttpServer.*` transport handles (`HttpServer.Listener`, `HttpServer.Exchange`, `HttpServer.BodyReader`, `HttpServer.BodyWriter`, `HttpServer.SseStream`, `HttpServer.WebSocket`) are single-owner handles minted only by their parent capabilities (`Network`, `Sqlite`, `Files`/`ReadFiles`, `Command`, `HttpServer`) and cannot cross process boundaries or enter typed mailboxes; `HttpServer.allow_bind(host, port)` narrows bind targets monotonically, and HTTP/1.1/TLS/SSE/WebSocket framing enforces named bounds (`MO_LIMIT_HTTP_SERVER_*`) and CR/LF header/SSE injection checks; `durable actor` blocks receive no capabilities at all.
  - **Layer 0 — zero build-time code execution:** `mo.toml` and `kit.toml` reject `build`, `hooks`, `scripts`, `postinstall`, `preinstall`, and `macros` (`E1110`); `mo deps` disables git hooks, `core.fsmonitor`, and submodules (`-c core.hooksPath=/dev/null -c core.fsmonitor=false -c submodule.recurse=false`, `GIT_CONFIG_GLOBAL=/dev/null`, `GIT_CONFIG_NOSYSTEM=1`), strips `GIT_CONFIG_*` overrides, and rejects symlinks, non-regular files, and file/byte limits before hashing.
  - **Layer 4 — default-deny capability-jailed dependencies:** omitted `allow` in `mo.toml` defaults strictly to `allow = []` (pure only); transitive paths intersect ceilings unless fixed by the root `mo.toml`; `mo-check/src/ceilings.rs` enforces ceilings across direct uses, uncalled generic nominal instantiations, transitive generic parameter forwarding (`Dep1[T] -> Dep2[T]`), scoped capability-capturing closures entering restricted dependencies, and mutating `Files.File` operations; `MOBC` v0.5 encodes each module's 64-bit `capability_mask` and `crates/mo-bytecode/src/verify.rs` refuses any function parameter, result, capture, register, global, exposed type, transitive `HOST`/`SIM` call, or per-register closure capability flow (`CallClosure`/`TailCallClosure`) outside that mask (while keeping shared stdlib monomorphizations such as `List.map` free of false positives); `allow = ["ReadFiles"]` permits `ReadFiles.open` and read-only `Files.File` methods while statically requiring `"Files"` for `write_at`, `truncate`, `sync`, and `lock_exclusive`; and `mo diff` alarms (`capability_widened`) whenever any dependency's `allow` ceiling expands.
  - `Sqlite.Database` installs a per-connection SQLite authorizer blocking `ATTACH`, `DETACH`, `VACUUM INTO`, extension loading, and all `PRAGMA` statements outside an explicit read-only metadata/inspection allowlist (keeping `temp_store = MEMORY`).
- **Evidence:** `crates/mo-host`, `crates/mo-bytecode`, `crates/mo-upgrade`, `crates/mo-cli` (`package_ceiling_tests`, `package_git_tests`, `kit_and_recipe_tests`, `confinement_tests`), and `crates/mo-vm` tests; `ci/check_network.py`, `ci/check_golden.py`, `ci/check_programs.py`.
- **Not covered:**
  - SQL statements can still call SQLite built-ins `datetime('now')` or `random()` without `Clock` or `Random`.
  - Under `Command.allow_loopback(net)`, Linux Landlock `NetPort` rules filter TCP destinations and binds by port number rather than IP address.

### P8. File, SQLite, and Command capabilities cannot escape their granted directory

*`Files`, `ReadFiles`, `Files.File`, `Sqlite`, and `Command` resolve paths strictly beneath the directory handle they hold, rejecting `..` escapes, absolute paths, and escaping symlinks.*

- **Enforced by:** Lexical path normalization plus kernel-enforced `openat2` with `RESOLVE_BENEATH` on Linux (falling back to component-by-component `openat` with `O_NOFOLLOW` and bounded link/step limits on other Unix hosts) in `crates/mo-host/`. `Sqlite.open` resolves parent directories through the same confined resolver, creates new database files atomically with mode `0600` (which SQLite propagates to `-wal`/`-shm` sidecars while preserving permissions on existing files), and verifies database and `-journal`/`-wal`/`-shm` sidecars with `O_NOFOLLOW`/`SQLITE_OPEN_NOFOLLOW`. Under `mo serve --data DIR`, `Files`, `ReadFiles`, and `Sqlite` share `DIR` as their unified root while refusing application access to reserved durable-actor stores (`service.sqlite*`, `actors.sqlite*`, and `actors/`) via ASCII-case-insensitive prefix matching and resolved `(st_dev, st_ino)` checks (blocking case-insensitive APFS and in-root symlink bypasses across single-core and multi-core worker hosts), and `Command` fails closed at `DIR` root (and rejects root/store paths in `allow_workspace_paths`/`allow_read_path`) until narrowed via `Command.within("subdir")` to a non-store subdirectory.
- **Evidence:** `crates/mo-host` path-confinement, service-store protection, and hostile-symlink unit/integration tests (`real_files_confinement_symlinks_and_limits` and `protect_service_stores_blocks_files_readfiles_and_workers` in `crates/mo-host/src/lib.rs`, SQLite `0600` creation, store protection, and Command escape/fail-closed tests in `crates/mo-host/src/slice1d_tests.rs`), `mo_serve_unifies_data_root_protects_actor_stores_and_creates_0600_sqlite` in `crates/mo-cli/tests/serve_hybrid_tests.rs`, and golden tests (`tests/golden/cap-files-within-escape/`, `tests/golden/cap-files-locks-readonly/`).
- **Not covered:**
  - Concurrent external processes renaming intermediate directories during a lookup remain outside P8.

### P9. Stack, call depth, and heap are bounded

*Every VM process enforces `--max-stack` (default 8 MiB), `--max-depth` (default 10,000), `--max-heap` (default 1 GiB, accepted by `mo run`, `mo test`, `mo query`, and `mo serve`), and per-value ceilings (`MO_LIMIT_VALUE_BYTES`). Exceeding any limit stops cleanly with a defect report.*

- **Enforced by:**
  - `mo-vm` stack/depth checks and hierarchical `mo-heap` `HeapBudget` accounting (`HeapBudget::child` with root-anchored `LOCAL_QUANTUM` reclamation) bounding root, spawned child, HTTP handler, swapped, upgraded, and offloaded `PureHostIo` heaps under one aggregate `--max-heap` ceiling.
  - Cross-process mailbox messages and parked `send_wait` buffers (`ChargedBytes`), `ExitReason::Stopped` text in signals/exit history (`BudgetLease`), and queued multi-core `SpawnJob` closure seeds (`BudgetLease`) are RAII-charged against the root `HeapBudget` and trigger `OutOfMemory` cleanly when saturated.
  - Non-blocking `mio` `epoll`/`kqueue` `SocketReactor` (`crates/mo-host/src/reactor.rs`) drives `HttpServer` and outbound `Network` sockets with 0 Hz idle CPU and bounded total write deadlines (`MO_LIMIT_HTTP_SERVER_WRITE_TIMEOUT_MS`), reserving `IoPool` threads strictly for blocking SQLite/file/command/DNS work; `Opcode::Sim` calls into `DurableActorHost` suspend callers with `MO_LIMIT_ACTOR_CALL_TIMEOUT_MS` (30 s) deadlines and pre-dispatch cancellation rather than blocking OS scheduler threads.
  - Service handlers, queries, tests, and `mo run --sandbox` additionally enforce instruction budgets (`MO_LIMIT_SERVICE_WORK`, `--max-work`). `mo run --sandbox` splits execution into two confined/rlimited stages (Stage 1 compiles untrusted source to a private `0700` scratch `.bc` with `Network::Denied` and read-only source access; Stage 2 executes verified bytecode under `Image::init_bounded_remaining` so `--max-work` bounds both global initializers and `main`) and caps parent stdout/stderr capture to `MO_LIMIT_COMMAND_OUTPUT_BYTES` (4 MiB).
- **Evidence:** `crates/mo-heap` hierarchical budget tests, `crates/mo-vm` VOPR byte-conservation invariants, `crates/mo-service` durable actor cancellation tests, `crates/mo-cli/tests/{confinement_tests,reactor_http_network_tests,sim_offload_and_memory_tests}.rs`, and `ci/check_cli.py` limit tests.
- **Not covered:**
  - Default `mo run` enforces no wall-clock or instruction limit.
  - Native allocations outside `mo-heap` (such as SQLite's internal C page cache, TLS session state, and OS thread stacks) are bounded by connection/worker counts and OS `rlimit` rather than counted byte-for-byte in `HeapBudget`.

### P10. Defects stop cleanly with isolated heaps

*Arithmetic overflow, division by zero, `stop`, and budget exhaustion terminate only the failing VM process, render a defect report from readable registers only, and reclaim the process heap whole.*

- **Enforced by:** `mo_bytecode::VerifiedBytecode` immutable typestate required by `mo-vm` (`Image::init*`, `PreparedUpgrade`, `CodeServer`) and `mo-jit` (`CompiledJitImage::compile`); `crates/mo-vm` stop handling and `mo-bytecode` readability replay; panic-safe `mo-jit` FFI helpers (`crates/mo-vm/src/jit_runtime.rs` wraps all 39 `extern "C"` helpers in `State::guard` with `catch_unwind` + post-`enter` `resume_unwind`, eliminates panicking `expect`/`assert!`/`unreachable!` calls, and `crates/mo-jit/src/abi.rs` maps unknown exit statuses to `JitExit::Trap`); per-process isolated heaps in `mo-vm` (`HttpServer.accept_spawn` isolates every HTTP connection in its own process; durable actor handlers roll back uncommitted state and capture a bounded failure record).
- **Evidence:** `crates/mo-vm` defect and JIT panic-unwind tests (`jit_helper_panic_unwinds_cleanly_without_abort` in `crates/mo-vm/tests/jit_differential.rs`), `ci/check_offline.py`, `ci/check_offline_core.py`, and Lean 4 differential checks (`ci/check.sh lean`).
- **Not covered:** Differential tests against Lean exercise pure, acyclic, zero-capability Core programs, not live multi-threaded socket workloads.

### P11. Restored saved-state and export bytes are schema-validated before execution

*Loading a service snapshot, replaying a recovery log, accepting an actor cross-heap message, or opening an exported `.moex` artifact validates every encoded tag, length, collection distinctness invariant, and type schema before any handler sees the value.*

- **Enforced by:** `crates/mo-heap` saved-value codec (`MOSV`), `crates/mo-service` store/export verification (generation ID, sequence coverage, page checksums, schema digest, trailing SHA-256), and `crates/mo-upgrade` offline checks.
- **Evidence:** Lean 4 proofs of saved-state round-trip and schema refusal (`formal/MoCore/Saved.lean`) and replay-verdict soundness (`formal/MoCore/Verdict.lean`), TLA+ export/capture/swap models (`models/`), `ci/check_export.py`, `ci/check_fetch.py`, `ci/check_offline.py`, and `ci/check_kill_loop.py`.
- **Not covered:** `formal/MoCore/Saved.lean` models the format and proves schema checks at the specification level; byte-for-byte Rust-vs-Lean equivalence rests on test suites rather than a verified extraction.

---

## Control-plane and upgrade boundaries

- **Unix-socket administration (`--admin-socket`):** Public HTTP listeners serve only application routes—never operator views or code uploads. Live introspection (`mo-overview` through `mo-failures`), `mo fetch`, `mo query`, and `mo push` bind exclusively to an opt-in mode-`0600` Unix domain socket staged in a private `0700` directory and atomically renamed into place (with zero process-global `umask` mutations). Flight recordings (`.motrace` from `mo run --record`) are written mode-`0600` without ambient process OS environment dumps, and `mo replay --to-test` redacts secret headers and secret env keys.
- **No unattended LLM live deploys:** Runtime self-healing happens at the process/supervision boundary; code fixes are verified offline (`mo replay --fix`, `mo diff`, `mo rehearse`) and reviewed by a human before deployment.
- **Fail-closed multi-actor upgrades:** If any peer durable actor commit or scheduler activation fails during a live multi-actor upgrade, `mo serve` aborts remaining uncommitted peers, refuses the admin reply without advancing active generation state, and exits fail-closed (code `70`) with an actionable `--upgrade` convergence command; folder-only `mo serve --data DIR` validates all discovered durable actor stores match before startup.
- **Confined upgrade compiler & `Command` children:** Upgrade compilers receive an empty environment, closed store descriptors, and child limits. `Command` uses an explicit executable allowlist, authorized paths, a scrubbed environment, and a process-group timeout. Supervised operations use the OS boundary below.
- **Write access to `--data DIR`:** Anyone with filesystem write access to a service's data folder holds full state and upgrade authority over that service.

---

## Child confinement by platform

| Boundary | Linux | Apple Silicon macOS |
| --- | --- | --- |
| `Command` reads and writes | Landlock grants system paths, the executable, the work and temp directories, and explicit path grants. | Seatbelt grants system paths, the executable, the work and temp directories, and canonical explicit path grants. |
| `Command` network | Seccomp filters socket types (blocking `listen`/`accept` unless an unnarrowed loopback grant permits ephemeral `bind(0)`). Landlock limits TCP connections to ports listening on loopback when the child starts, intersected with an explicit port list when given. | Seatbelt denies network by default. With a loopback grant, the profile permits outbound TCP to `localhost:port` for ports listening on loopback when the child starts, intersected with an explicit port list when given. The exec trampoline uses one private Unix status socket, unlinked before the target runs. |
| `mo run --sandbox` | Landlock grants read-only or writable access to the selected root. Seccomp denies the network unless the host allowlist enables it. | Seatbelt grants read-only or writable access to the canonical root. It permits outbound networking only when the host allowlist enables it. Mo applies the host allowlist on both platforms. |
| Upgrade or bundle compile | Landlock confines writes to the scratch directory and seccomp denies networking. | Seatbelt confines writes to the canonical scratch directory and denies networking. |
| Child limits | CPU, address space, and core dumps. | CPU and core dumps. The VM's heap, stack, and work limits still apply. |

Linux requires Landlock ABI 3 for filesystem confinement and ABI 4 for Command network grants. macOS requires an executable `/usr/bin/sandbox-exec`. An error compiling or applying its profile refuses the child. Seatbelt resolves file grants to canonical paths and permits metadata lookup for path resolution. It restricts file contents to the granted paths. Linux filters sockets by syscall and TCP port. Seatbelt's `localhost` matcher covers addresses on the current host, including its non-loopback interfaces, for the allowed port. See [Microsoft's Seatbelt backend documentation](https://github.com/microsoft/mxc/blob/main/docs/backends/seatbelt/seatbelt-backend.md#what-seatbelt-can-and-cant-enforce).

## Gaps

These are explicitly not guaranteed today (open P0/P1 audit items are tracked in [ROADMAP.md](../ROADMAP.md)):

1. **Bundled C dependency (SQLite) & Cranelift JIT.** While all 17 non-JIT Mo crates enforce `#![forbid(unsafe_code)]` (with `mo-jit` confining two `unsafe` blocks to its 80-line `trampoline.rs`) and link zero OpenSSL, SQLite itself is C code compiled into `rusqlite` (`bundled` feature), `ring` contains assembly/C cryptographic primitives, and `mo-jit` emits native machine code via Cranelift.
2. **OS-level confinement applies at the child boundary.** Ordinary `mo run`, `mo test`, and the `mo serve` parent use Mo's capability boundary and safe-Rust runtime. `Command` children and `mo run --sandbox` stages fail closed when OS confinement is unavailable (unless `--unconfined` is explicitly passed to `mo run --sandbox`).
3. **Native allocations outside `HeapBudget`.** Aggregate process-tree VM heaps, mailboxes, exit messages, spawn seeds, and `PureHostIo` buffers are bounded by `--max-heap`, while C/OS allocations (SQLite page cache, TLS buffers, OS thread stacks) rely on connection/worker limits and OS `rlimit`s.
4. **Verified bytecode, not verified compiler.** A bug in `mo-check`, `mo-lower`, or `mo-codegen` can produce verified bytecode that miscompiles the source semantics; Lean proofs cover pure sequential Core + 28 modeled I/O ops only (120 of 148 `IoOp`s are unmodeled stop stubs).
5. **Process-kill tests do not prove power-loss durability.** SIGKILL recovery drills validate crash consistency across process death with an intact OS page cache, not arbitrary disk firmware reordering.
6. **Concurrent external filesystem mutations** are outside P8.
7. **Inherited non-`O_CLOEXEC` parent file descriptors.** Mo opens its own SQLite, file, store, and Unix-socket descriptors with `O_CLOEXEC`, but under `#![forbid(unsafe_code)]` does not invoke raw `close_range`/`fcntl` loops on arbitrary descriptors `>= 3` leaked by an external parent process.
