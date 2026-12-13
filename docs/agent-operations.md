# Write a finished Mo program

This page is the procedure for a finished Mo program. Correct Mo is Language Reference v0.9.5. `mo guide --reference` prints that reference. Section 13.4 says this guide covers how to work with the `mo` command, a small complete program with its tests, and when a task is done.

## Know this build

The language headings below use the present tense of the reference.

This build runs `mo check`, `mo run`, `mo test`, `mo format`, `mo fix`, `mo guide`, `mo doc`, `mo emit`, `mo build`, `mo serve`, `mo fetch`, `mo push`, `mo replay`, `mo rewind`, `mo query`, `mo history`, `mo diff`, `mo statechart`, `mo bench`, `mo install`, `mo mcp`, `mo lsp`, `mo deps` and `mo kit`.

`mo fix FILE` makes each edit that `mo check` shows as an error's only fix, checks again, and prints the errors that are left, as `mo check` does. It rewrites only the files it is given. `mo format --stdin` formats standard input to standard output for editors without touching files on disk.

`mo emit FILE -o OUT` checks the program as `mo check` does, then writes its bytecode to `OUT`. `-o` is required, and `OUT` is never a source file of the program. A module with neither `main` nor a `durable actor` is E0079, as for `mo run`, and a file that cannot be written is E1404. `mo run OUT [ARGS...]` loads, verifies and runs an emitted bytecode file directly without source files; an unreadable or invalid bytecode file is E1404, a durable-actor entry module is E1408, and a module without `main` is E0079.

`mo build FILE -o OUT` packages verified bytecode with the Mo VM in a single executable for the current platform. Copy the executable to another machine of the same architecture and OS. The program takes its original arguments. Use `--root` and `--state-dir` to select its runtime folders and `--asset-dir` to embed the files that its `ReadFiles` capability sees. The executable checks the embedded payload's SHA-256 before loading it. On Apple Silicon the build applies an ad-hoc signature.

`mo check --reuse --json FILE` reports parameter ownership, constructor allocations, and reuse instructions with bytecode positions and source spans. `mo test --coverage --json --lcov PATH FILE` emits coverage records for the project's modules and writes LCOV line and branch data. A function counts as covered by a promise when one of its promise checks executes.

`mo run [--root DIR] [--state-dir DIR] FILE [ARGS...]` grants `DIR` (`.` by default) as the starting folder for `Files`, `ReadFiles` and `Command` (and `Sqlite` unless `--state-dir` sets a separate folder for `Sqlite`), refusing an unreadable folder with E1404 while keeping relative-path containment inside each folder. `mo install FILE [--name NAME] [--bin-dir DIR] [--root DIR] [--state-dir DIR]` compiles `FILE` to verified bytecode under `DIR/.mo-libexec/<name>.bc` (`~/.local/bin` by default) and writes an executable launcher `DIR/<name>` (accepting leading `--mo-root` and `--mo-state-dir` overrides at run time).

`mo check --emit=symbols FILE` checks a program and prints its symbol, call and test index as JSON. `mo run --sandbox FILE.mo [ARGS...]` runs source under capability and OS limits; it does not accept bytecode, `--state-dir` or `--record`. A sandbox timeout exits 124.

A `durable actor Name ... end` declaration (reference 11.7) can be paired with a `main` HTTP/MCP server built on `HttpServer`, `Web` and `Mcp` (reference 11.6) or served directly over `mo serve --data DIR`. `mo test` runs `Actor.start(ActorType)` and `Actor.start_at(ActorType, at)` in memory and starts an actor automatically only in its recovery check, below. Tests and examples can send calls with `Actor.send(handle, ActorType.call, args...)`, read state with `Actor.state(handle)` (`E0098` outside tests, examples and promises), advance its fake clock, and crash/restart through the real log and snapshot path backed by an in-memory store. `send` returns the projected handler reply inside `Result(ProjectedReply, SimulationError)`; an application `Error` is still inside `Ok`. Helpers may receive the handle. A promise whose inputs include an actor capability is E1400. `mo run` on a durable-actor entry module refuses with E1408, "mo run does not start durable actors; use mo serve". Importing an actor module does not start it.

This build checks, formats, fixes, tests and runs pure-Mo HTTP/REST, WebSocket, SSE and MCP servers (reference 11.6) built on the `HttpServer` capability, Phase 2 isolated-heap processes (`Processes`), and the stdlib modules `lib/http-server.mo` (`use HttpServer`), `lib/web.mo` (`use Web`) and `lib/mcp.mo` (`use Mcp`). `Web.Router(C)` provides typed route registration (`get`, `post`, `put`, `patch`, `delete`, `get_json`, `post_json`, `put_json`, `patch_json`, `delete_json`, `ws`, `sse`, `scope`), middleware (`wrap`, `cors`), confined static asset serving (`static_dir`, `static_response` with MIME types, `ETag`/`304`, `HEAD`, `X-Content-Type-Options: nosniff` and fingerprinted `Cache-Control`), exhaustive `case` error-to-status mapping (`domain_error`, `json_result`, `map_errors`), OpenAPI 3.1.0 at `GET /openapi.json` and `/docs` from `Json.schema[T]()` (`with_openapi`), and process-backed pub/sub and job pools (`pubsub_start`, `job_pool_start`). `Mcp.server` serves Streamable HTTP MCP (`"2025-06-18"`) with `Json.schema[T]()` tool schemas. Run standalone servers with `mo run [--watch] FILE` (`--watch` polls `.mo` and `mo.toml` files and restarts on edits); run servers paired with `durable actor` state with `mo serve FILE --data DIR [--port N] [--bind HOST] [--ready-file PATH] [--admin-socket PATH]`, which injects live durable actor handles into `main`, roots `Files`, `ReadFiles`, `Command`, and `Sqlite` inside `DIR` (while refusing access to internal actor stores `service.sqlite*`, `actors.sqlite*`, and `actors/`), and performs two-version bytecode hot code swaps across `mo push` upgrades without dropping the bound HTTP listener or in-flight processes. In `mo test`, `Web.handle(router, ctx, req)` and `Mcp.handle_json(srv, ctx, raw)` dispatch directly in memory with zero sockets, and `HttpServer.fake()` tests full transport, TLS, streaming, SSE and WebSocket framing deterministically.

This build also checks, formats, fixes, tests and runs composable in-process `actor Name ... end` and persistent `durable actor Name ... end` capabilities (reference 11.7, E0111). An `actor` declares private `state`, `calls` (handlers taking `(state: State, now: Time, ...)` and returning `Reply`, `(State, Reply)` or `Result((State, Reply), E)`), optional `every` timers, and optional `promise` / `promise on call` invariants, with no `token` clause. A `durable actor` persists state transitions in SQLite WAL/snapshots under `--data` across restarts and `mo push` reloads. `main` can receive in-process actors under `mo run` and `durable actor` handles under `mo serve --data DIR`. Tests can start either kind deterministically with `Actor.start(RateLimiter)` or `Actor.start_at(RateLimiter, time)`. Callers hold an opaque `Name` capability and invoke calls with dot syntax (`limiter.allow(key)`, `limiter.count`) or `Actor.send(limiter, RateLimiter.allow, key)` (plus `Actor.state`, `Actor.advance`, `Actor.crash` and `Actor.restart` in tests). `mo test` automatically runs `Module.service.recovery` and `Module.service.promise.N` on every `actor`.

Flight recording, time-travel debugging, chaos testing, and the live control plane are built in: `mo run --record FILE.motrace` captures canonical `.motrace` capability traces. `mo replay FILE.motrace [--fix REVISED.mo] [--to-test [-o OUT.mo]]` replays any `.motrace` offline with zero I/O, verifies candidate fixes, or synthesizes a standalone zero-I/O `test` block. `mo rewind FILE.motrace [--step N] [--back N] [--watch-var VAR] [--inspect PATH] [--fix FILE] [--mcp]` steps deterministically through any `.motrace` or serves the 6-tool stdio JSON-RPC 2.0 Time-Travel MCP (`rewind_state`, `rewind_back`, `rewind_goto`, `rewind_watch_var`, `rewind_inspect`, `rewind_verify_fix`). `mo test --chaos [--seed N] [--chaos-runs M]` injects seeded faults across fake capabilities and shrinks failing fault subsets to a minimal reproducer; spec code also has `Files.crash(files, seed)` (512-byte sector tearing for unsynced writes), `Network.with_chaos(net, seed, rate)`, `Sqlite.with_chaos(sq, seed, rate)`, and `Clock.with_jitter(clock, seed, max_skew)`. On `durable actor` servers, `--admin-socket PATH` exposes a mode-0600 Unix control plane (`/mcp` operator/upgrade views `?actor=NAME` or `X-Mo-Actor: NAME` routed via `ProtocolServer` and `mo push`), and `use Inspect` provides Moldable `InspectView` projections (discovered automatically via `fn inspect_view(s: State) : Inspect.InspectView`).

`mo test --record DIR FILE.mo` writes a private `.motrace` for each failing test and shrunk promise counterexample. Run `mo rewind DIR/FILE-N.motrace` to inspect the failure, or `mo replay --to-test DIR/FILE-N.motrace` to print a regression test. Recordings made from Mo source include the loaded workspace modules, so rewind can open those traces after the original files move. Existing version 1 traces still use the original source paths.

Use `mo mcp` over stdio for `mo_check`, `mo_diagnostics`, `mo_test`, `mo_diff`, `mo_replay`, `mo_fix`, and `mo_symbols`. Position tools `mo_type_at`, `mo_hover`, `mo_definition`, `mo_references`, and `mo_rename` take a `file`, a 1-based `line` and `column`, and an optional program `entry`. Rename returns edits for the caller to apply. `mo lsp` reads open buffers over stdio, offers completion and signature help, and supports hover, definition, references, symbols, rename, formatting, and quick fixes. Typed positions can remain available on incomplete source. An example still running after one second is reported as interrupted. See `editors/README.md` for editor setup.

`mo run --sandbox --unconfined` still supervises the child process and enforces its timeout, CPU limit, and VM heap limit on Unix. Linux also limits the child's address space. macOS does not support that address-space limit.

Treat on-disk `.motrace` recordings as private. `mo replay --to-test` redacts recognized credential headers (including Arvo's `X-XSRF-TOKEN`) and sensitive `Env.get` results. It refuses export when it cannot safely redact a recorded copy. A redacted lookup preserves `None` or returns `Some("<REDACTED>")`; a handler that relies on the original value may behave differently during replay.

A `mo.toml` dependency is held to a default-deny capability ceiling: omitting `allow` defaults strictly to `allow = []` (pure code only), while `pkg = { path = "../dir", allow = ["Files"] }` lets that package's code use `Files` and the handles it opens and nothing else. `mo check` refuses a value that is, or holds in a field, a capability outside the list with E1111 at the place it is written, in that package or in any package it brings in, and compiled `MOBC` v0.5 bytecode encodes each module's capability mask so the load-time verifier rejects unauthorized capability types or `HOST` operations. What the entry program's own `mo.toml` allows a package is final; transitive paths intersect ceilings so no other package widens it. `mo.toml` also refuses `build`, `hooks`, `scripts`, `postinstall`, `preinstall` and `macros` with E1110 (zero build-time code execution). If two dependencies expose `Utils`, use their dependency keys and distinct aliases, such as `use PkgA.Utils as AUtils` and `use PkgB.Utils as BUtils` (reference 10.3).

A dependency can come from a git repository: `pkg = { git = "https://host/owner/pkg", rev = "v1.2.0" }`, where `rev` is a tag, a branch or a full commit id and `allow` and `src` work as for a path. `mo deps` fetches each one, and the ones those bring in, into `.mo/deps/` beside the entry `mo.toml` and records its commit and a SHA-256 of its files in `mo.lock`. Commit `mo.lock`; commit `.mo/deps/` too to build with no network, or leave it out and run `mo deps` after a clone. `mo check`, `mo run` and `mo test` never use the network: they read `.mo/deps/` and refuse with E1110 a dependency that has not been fetched or whose files differ from `mo.lock`. `mo deps` refuses a tag that now points at different files; `mo deps --update` fetches everything again and rewrites `mo.lock`.

`mo test` runs one recovery check for each actor in the program, named after its module, such as `Counter.service.recovery` (reference 12.5). Its author writes nothing for it. It invokes calls with generated arguments, advances the fake clock, crashes and restarts the actor on an in-memory store, and checks that each restart recovers the state the actor held before its crash. `--list` prints it after its module's other checks, and `--only` and `--in` select it. An actor's own promises (reference 12.2) are checked on the same sequences. Each is named after its position, such as `Counter.service.promise.1`, listed just before the recovery check, and judged after every step it covers, restarts included. A failing promise prints its shrunk sequence with `broke` on the step that made it false, the states around that step and the condition that was false. Every actor check runs its whole plan of 200 sequences, which `--calls` caps; `--seconds` does not apply. A promise body that runs past `MO_LIMIT_SERVICE_WORK` stops with that bug. For `counter.mo` under Run a durable actor, `mo test counter.mo` prints `passed Counter.service.promise.1  counter.mo:7:3`, `passed Counter.service.promise.2  counter.mo:12:3` and `passed Counter.service.recovery  counter.mo:3:1`, then `3 passed, 0 failed, 0 stopped`. A failing check prints the numbered steps of a shrunk sequence, with literal arguments and each step's outcome, then the state before the crash and the state recovery produced. When the start value stops, the check stops with that bug.

`mo check --emit=bytecode FILE` prints the program's bytecode as indexed text, with a `services` section holding one descriptor for each module that declares an actor, including imported modules. It works on a module without `main`. `mo emit FILE -o OUT` writes the same descriptors and accepts a `durable actor` module without `main`. Neither command evaluates an actor's start value, and `mo run` still refuses durable-actor entry modules (E1408). `mo check --emit=core FILE` shows the start value and timer intervals as ordinary functions but no actor registration, so Core output alone cannot reconstruct a durable actor.

A call returning `State` or `Result(State, E)` is read-only. Only `(State, Reply)` and `Result((State, Reply), E)` save new state on success. An `every` timer returns replacement state. A selected generic handler gets E0100, "a service handler is generic". State, handler inputs and handler results must contain neither capabilities nor function values; E0104 reports this restriction.

Actor call names cannot end in `?` (E0106). Call arguments after State and Time, projected replies and application errors must have visible fields and cases, including nested types (E0105). Import a wire type with `(..)` to expose its representation. State used as a reply must also pass these wire checks.

`mo serve` runs standalone `durable actor` programs (`ProtocolServer` MCP `"2025-11-25"`) and hybrid `durable actor` + `main` servers (`HttpServer`/`Web`/`Mcp`). For standalone durable actors, HTTP policy, JSON-RPC validation and wire values run in embedded Mo; native code owns sockets, capabilities and store dispatch. The transport's byte, node, work and memory ceilings are internal bounds, not language configuration. `mo run` still refuses durable-actor entry modules, and `Actor` in tests provides no networking.

Public HTTP (`--port N`) exposes the `main` server's routes when `main` is declared (or, for a standalone `durable actor`, only that actor's declared `calls`). Passing `--admin-socket PATH` binds a mode-0600 Unix domain socket authenticated by OS filesystem permissions (unlinked on clean shutdown; a leftover socket from a crash is replaced, while a regular file or symlink at `PATH` is refused with E1409). Over `--admin-socket`, `/mcp` (accepting `?actor=NAME` or `X-Mo-Actor: NAME` when multiple durable actors exist) lists `mo-overview`, `mo-state`, `mo-mailbox`, `mo-timers`, `mo-memory`, `mo-supervisor`, `mo-log`, `mo-export` and `mo-failures`, followed by the upgrade tools `mo-upgrade-open`, `mo-upgrade-page` and `mo-upgrade-commit`, as Upgrade a running service says. Only the nine operator views are read-only; the three upgrade tools carry `readOnlyHint: false`, and commit carries `destructiveHint: true`. These read-only operator views share a separate admin rate bucket and do not invoke handlers or enter the mailbox, recovery log or supervisor counts. `mo-state` accepts an optional `path` array of field names and indexes; bounded output marks truncation and `complete: false`, and a value too large to show becomes `{"truncated_bytes": N}` while the values after it still render. A list view that does not fit one reply reports `truncated`, the number of items left out, and `next`, the arguments for the following page: `mo-mailbox` and `mo-timers` take `offset`, `mo-supervisor` takes `after` and `before`, and `mo-log` takes `after`. Separate observations are not one atomic snapshot. `mo-log` retains committed message metadata only since the last snapshot; in-memory supervisor events disappear when the process exits. `mo-export` with `{"kind":"state"}` starts an immutable MOEX v1 state export; use the returned `next` arguments to read subsequent base64 pages. Each page identifies its export, durable recovery sequence and encoded-state sequence (which can differ after a snapshot failure). The final page releases the pin. A new export replaces the previous state export; 60 seconds without a page expires it. Refused generations never return another export’s bytes. Pins use native memory outside the handler heap. `mo-failures` lists retained handler failures and current capture refusals; `after` selects the next record page. A handler failure reports `record: ID` or an explicit `record unavailable` reason before its reply. Application `Error` replies and admission refusals are excluded. Captures preserve pre-call state, arguments, arrival time, budgets, identity and bounded stack context; read-only failures never enter the recovery log. Retention keeps first/latest per kind, up to 64 records and 64 MiB of framed records. A repeating kind replaces its own latest record and never evicts another kind, so a repeat that does not fit is refused. A new kind evicts, as a whole, the kind whose latest record is oldest. Records survive snapshots. `mo-export` accepts `{"kind":"failure","failure":ID}` and has an independent failure pin. Run `mo fetch --admin-socket PATH [--actor NAME] --export failure ID --out failure.moex` for a verified private artifact, or `mo query FILE FUNCTION --admin-socket PATH [--actor NAME]` (with `--failure ID` for a failure) to query live state or a failure directly. On the service host, `mo history`, `mo replay` and `mo query` read a stopped data folder or an artifact without starting the server, as Diagnose a failure offline says.

A few forms the reference requires are still unfinished. `mo check` reports E1103 for a form the checker has not implemented, with a headline that says so, such as "this constant's call dependencies are not implemented". It reports E1150 for a form it checks but cannot compile yet, such as a constant's function value whose reads of later constants form a cycle. The headline is "this constant's deferred function needs globals not yet initialized". E1103 and E1150 mean this toolchain has not implemented that form. `mo run` and `mo test` report the same code for the same form.

If the reference offers another way to write the same behaviour from forms that compile, use that instead. Keep the unfinished form only when the reference requires it and offers no other way to write the same behaviour.

Every `Int`, `Float` and `Bytes` function listed in reference section 14 compiles and runs, whether called with a dot, through its type's module, or as a function value. This includes checked, wrapping and saturating integer arithmetic, integer conversions, float rounding and classification, and UTF-8 decoding.

`Byte.to_int` and `List.sum` also compile and run through dot calls, module calls and function values. `sum` supports `Int`, `BigInt`, `Decimal` and `Float`, adds from the left, and returns the type's zero for an empty list. Integer and decimal overflow stop the program, as with `+`.

Every `BigInt` function in reference section 14 compiles and runs, including `abs`, `min`, `max`, `pow`, `floor_div`, `floor_mod` and `to_int`. `Random.int` and the fake constructor `Random.seeded` also compile, including as function values.

`T.to_text(x)` and `T.compare(a, b)` work as well as `x.to_text` and `a.compare(b)` for every type with `Text` or `Order`, written through the type (`Text.compare`, `Option.to_text`), a type parameter, or the module that declares the type (`Shapes.to_text`), and `T.to_text` and `T.compare` are function values. A case without fields can be the receiver directly, as in `Less.compare(Greater)` or `EntryKind.Folder.to_text`. `Ordering`, `Entry`, and `Map` support `to_text` and interpolation. Maps print entries in insertion order, with text and character keys and values quoted and escaped.

`Env.get` runs on real or fake capabilities. Tests, examples and promises can construct a fake with `Env.of`. `clock.sleep(duration)` pauses on a real `Clock` and advances `Clock.fixed` by `duration` without waiting.

`Network` and `Connection` run (reference section 14). `network.connect(host, port, within)` opens a TCP connection, `network.connect_secure(host, port, within)` opens a TLS 1.2+ connection verified against the system's root certificates and `host` (returning `Error(Network.Certificate(reason: reason))` on certificate or host mismatch), `connection.send(bytes)` and `connection.receive(most)` use it, and `within` is one deadline for all of them. `network.allow_hosts(hosts)` narrows a real or fake `Network` to the `"host"` or `"host:port"` destinations in `hosts`, refusing any other destination with `Error(Network.Refused(host: host, port: port))`. `NetworkError`'s cases are written with `Network.` in front, as in `Error(Network.TimedOut)`. In tests, examples and promises, `Network.fake({"example.org:80": {request: reply}})` answers a `connect` or `connect_secure` connection that sends exactly `request` with `reply`. Any other request gets `Error(Network.Broken(reason: reason))`, and the reason names the line that differs. `bytes.slice(from, to)` and `Bytes.join(parts)` cut and join `Bytes`. `Network.fake_scripted(scripts)` scripts `Network.FakeReply` queues (`Respond`, `Fail`, `TruncateAfter`) matched by `(method, url_prefix)` when a connection sends a complete HTTP request. `Network.recorded_calls(network)` lists scripted requests in completion order even when the connection never reads the reply.

`Sqlite` and `Sqlite.Database` run with `PRAGMA foreign_keys = ON` (reference section 14). `sqlite.open(path)` opens or creates a SQLite database inside the capability's folder (creating new database files atomically with mode `0600` so WAL/SHM sidecars inherit `0600`, while preserving existing file permissions; `sqlite.open(":memory:")` opens a private ephemeral in-memory database without touching disk), `database.run(statement, values)` runs one statement with `Sqlite.Value` arguments (`Sqlite.Null`, `Sqlite.Integer`, `Sqlite.Real`, `Sqlite.String`, `Sqlite.Blob`), `database.execute(statement, values)` returns `Sqlite.ExecResult(changes, last_insert_rowid)`, and `database.query(statement, values)` returns `Sqlite.Rows(columns, rows)`. `Sqlite.decode[T](rows)`, `Sqlite.decode_one[T](rows)` and `Sqlite.decode_optional[T](rows)` decode rows by column name into a struct `T` (`Int`, `Bool`, `Float`, `Text`, `Bytes`, `Decimal`, `Time`, `Date`, `Option`, and nested `Json` types) with `SqliteDecodeError` (`MissingColumn`, `TypeMismatch`, `InvalidValue`, `ExpectedOneRow`), and `Sqlite.transaction(db, work, on_sql)` runs `BEGIN IMMEDIATE ... COMMIT` with automatic `ROLLBACK` on `Error` (with `Sqlite.transaction_with(db, ctx, work, on_sql)` when passing explicit context). `SqliteError` cases (`OutsideFolder`, `NotPermitted`, `SqlFailed`) and `Sqlite.Value` cases are written with `Sqlite.` in front. `ATTACH` and `VACUUM INTO` fail with `Error(Sqlite.NotPermitted(reason: reason))`, and paths leaving the folder fail with `Error(Sqlite.OutsideFolder(path: path))`. In tests, examples and promises, `Sqlite.fake()` keeps databases in memory so two opens of one path on one fake share tables and rows. On a fake database, `database.stats()` returns `Sqlite.QueryStats(query_count, exec_count, statements)` recording parameterized SQL templates without bound values, and `database.reset_stats()` clears them.

After `use Command`, `Command` runs confined external programs without a shell (reference section 14). `command.within(folder)` narrows the working folder, `command.allow_programs(programs)` monotonically intersects allowed program basenames, and `command.run(program, args, within)` returns `Result(Command.Output, Command.CommandError)`. Escaping folders fail with `Error(Command.OutsideFolder(path: path))`, disallowed or path-bearing program names fail with `Error(Command.NotPermitted(program: program))`, and in tests `Command.fake(Command.replies(exchanges))` answers `(Command.Spec, Command.Output)` pairs built with `Command.spec(program, args)` and `.in_folder(folder)` without spawning a process. `command.allow_loopback(net)` requires a loopback-permitting `Network` capability to opt confined children into TCP access to ports listening on loopback at child start (keeping `socket(AF_UNIX)`, UDP, and non-listening ports blocked; Landlock filters TCP ports rather than IP addresses), and `command.spawn(program, args)` starts a supervised `Command.Process` handle (`proc.pid`, `proc.alive?`, `proc.kill()`, `proc.wait(within)`, killed and reaped automatically on drop).

`SecureRandom` draws cryptographically secure random bytes via `rng.bytes(count)` (`0..65536` bytes per call; `SecureRandom.seeded(seed)` in tests). `Bytes` also has `to_hex`, `Bytes.from_hex`, `to_base64url` (unpadded RFC 4648 §5) and `Bytes.from_base64url`. After `use Crypto`, `Crypto.sha256`, `Crypto.hmac_sha256`, `Crypto.constant_time_eq?`, `Crypto.seal`, `Crypto.open`, `Crypto.hash_password` and `Crypto.verify_password` provide pure-Rust cryptographic primitives with typed `Crypto.CryptoError`. After `use Date`, `Date` provides opaque validated Gregorian dates (`Date.from_ymd`, `Date.parse_iso`, `Date.from_time_utc`, `to_iso`, `add_days`, `add_months` with month-end clamping, `days_between`, `weekday`, `first_of_month`, `end_of_month`, `year_month`, `short_label`) with `Order`, `Hash`, `Equal`, `Text` and `"YYYY-MM-DD"` `Json`.

`Files` also supports binary and random-access file I/O with strict no-symlink confinement inside the capability's folder: `files.write_bytes(path, data)` replaces or creates a file with arbitrary raw bytes, `files.rename(from, to)` atomically renames a file within the capability's folder, and `files.open(path)` returns `Result(Files.File, FileError)` for positional binary I/O (`file.read_at(offset, count)`, `file.write_at(offset, data)`, `file.size`, `file.truncate(size)`, `file.sync`, `file.lock_shared`, `file.lock_exclusive`, `file.unlock`, with up to 64 open handles at once and 16 MiB per `read_at`). `ReadFiles` also provides `read_files.open(path)` returning a read-only `Files.File` that allows `read_at`, `size`, `lock_shared` and `unlock` while refusing `write_at`, `truncate`, `sync` and `lock_exclusive` with `Error(FileError.NotAllowed(path: path))`. `Files.in_memory` stores raw bytes so `write_bytes`, `rename`, `open` and every `Files.File` operation work identically in `mo test` while `read_text` still returns `Error(FileError.NotText(path: path))` on non-UTF-8 files. `Bytes` also provides `Bytes.empty`, `Bytes.zeroed(count)`, `Bytes.from_list(bytes)`, `bytes.to_list`, `Bytes.from_u16_be(n)`, `Bytes.from_u32_be(n)`, `Bytes.from_i64_be(n)`, `bytes.u16_be_at(offset)`, `bytes.u32_be_at(offset)` and `bytes.i64_be_at(offset)` for deterministic binary packing and unpacking, plus `bytes.empty?` and `bytes.compare_slice_at(offset, len, other)` for zero-allocation unsigned slice comparisons. Use `bytes.push(byte)` to append a byte. Anonymous functions can declare and assign their own local `var` bindings (including `+=`, `-=`, and field updates) while still forbidding writes to an enclosing function's `var` (E0090), and an inline anonymous function passed directly into a non-escaping parameter slot (such as `List.map` or `Sqlite.transaction`) may capture outer capabilities (`Console`, `Files`, `Sqlite.Database`, `Clock`, `SecureRandom`, `Network`) while escaping capability closures still fail E0091. Generic functions accept explicit multi-character type parameters `fn f[Key, Val](...) where Key: Equal + Text, Val: Summary`, omit brackets for left-to-right declaration-order single-letter parameters, `case ... end` supports an explicit final `else:` catch-all arm, `main` accepts `Result(Int, E)` alongside `Result(Unit, E)`, `ability Name ... end` defines static user abilities checked structurally, and bare `_ = expr` discards a non-`Result` value while still rejecting an unhandled `Result` (E0412).

For `v0.8` JSON interop and language ergonomics: `struct` fields and `enum` cases support `as "wire_name"` across `Json` (`to_json`, `from_json`, `from_json_strict`, `Json.schema`) and `Sqlite.decode`; `Option(T)` fields on structs and named enum cases emit keys on `Some` and omit `None` (matching `Json.schema`); `Json.decode` accepts `Json.Number` alongside `Json.String` for `Decimal` and `BigInt`; and `Bytes` has derived `Json` encoded as unpadded `base64url` strings. Scientific float literals (`1e-6`, `6.022e23`, `1_000.5E+3`) infer `Float`, byte literals (`b'a'`, `b'\n'`, `b'\r'`, `b'\t'`, `b'\\'`, `b'\''`, `b'\0'`, `b'\xFF'`) infer `Byte` in expressions and `case` patterns, `Float` provides `Float.pi`, `Float.infinity`, `Float.nan`, `finite?`, `Float.parse`, `min`, `max` and `to_int`, `Text.to_big` and `BigInt.parse` parse arbitrary-precision integers, `stop expr` accepts any `Text` expression, and module constants reorder uncalled function references (`handlers = [("ping", handle_ping)]`) before constants those handlers read.

First-party owned kits (`mo kit list`, `mo kit show NAME`, `mo kit add (NAME... | --from DIR) [--dir DIR] [--dry-run] [--force] [--json]`) copy audited, editable pure-Mo source directly into your project with zero runtime dependency or remote registry: `arvo-auth` (`Cookie`, `Session`, `Csrf`, `Auth`, `Audit`), `arvo-web` (`Changeset`, `Flash`, `Form`, `Inertia`, `Migrations`, `WebTest`), `worker-pool` (`Jobs` durable SQLite queue and supervised `Worker` pool), and `mcp-service` (pure-Mo `Mcp` starter). Use `mo kit add arvo-auth arvo-web` to install several together. Dependency notes omit kits in the same request and those with all files already present. For small pure utilities, Spec Recipes (`mo check --recipe DIR FILE`) verify a locally written implementation against a recipe's `recipe.toml` capability ceiling, required `exports`, and `spec.mo` examples, promises, and tests.

After `use Http`, a program calls an API over a `Network` (reference section 14). `Http.get(url)`, `Http.post(url)`, `Http.put(url)`, `Http.patch(url)`, `Http.delete(url)`, and `Http.request(method, url)` start a request (`http://` or `https://`), `.add_header(name, value)` (also `.header(name, value)`), `.with_header(name, value)`, `.bearer(token)`, `.query(name, value)`, `.form(pairs)`, `.json(value)` for any value with `Json`, `.text(text)`, `.bytes(content_type, body)`, `.within(timeout)` and `.max_body(bytes)` change it, and `.send(network)` gives `Result(Response, Http.HttpError)`. A response has `status`, `headers` and `body`, with `response.ok?`, `response.header(name)`, `response.headers_named(name)`, `response.text`, `response.json` and `Http.decode_json[T](response)`. A status such as 404 is a response. Redirects and reuse are opt-in through `follow_redirects(max_hops)` and `keep_alive`; `send` issues no automatic retries. In a test, `Network.fake(Http.replies([(request, Http.reply(200, body))]))` answers exactly that request, so the test builds the request the program builds. The order of `header` calls with different names does not matter.

See the corresponding program in the [agent quickstart](agent-guide.md).

`mo test` exits 1 with E1400 when it cannot build the inputs of a selected promise, such as one whose function takes a function. The headline is "this build cannot generate inputs for this promise". Keep the promise. Run the other examples, promises and tests by name with `--only`, as `--list` prints them.

For a false promise, `mo test` shrinks hidden inputs by deleting builder calls and simplifying their arguments, never by editing hidden fields. Same-call companions stay whole. Builder and structural shrinking share 200 additional subject trials and the original deadline; the result is not guaranteed minimal. Each generated tuple can record at most 4096 builder recipes, including recipes made during unsuccessful starts. If recording runs out, generation continues unchanged. A passing tuple still passes; a failing tuple keeps its original counterexample and reports E1404 with the headline "promise shrinking is limited because builder recording is incomplete".

For a promise on a generic function, `mo test` generates and shrinks inputs for every concrete instantiation already in the program, including anchors and program uses. It keeps complete type-argument lists, without cross-products or default types. `--list` and `--only` use the source promise's name. Each concrete instance has a separate result and counts separately in the totals. Its text result names the instance, and its JSON result adds an `instance` field with the concrete name and types. An unsupported instance refuses the selected set before initialization or tests run.

`mo test FILE --strength DIR` measures how many wrong versions the intent kills. It runs the program's own checks first, then each `.mo` file in `DIR`, which replaces named declarations of one module, against the same checks on the same fixed plan, and prints one `strength` record. Its rate counts the versions a promise or an example kills; a version that only a test or a recovery check kills is `killed_by_test`, counted in `killed_any` but not in the rate. A wrong version that stops is kept out of the rate, and so is one that does not check or changes a digest, unless a `counted` file in `DIR` lists it: a listed one stays in the rate as not killed. A plan cut short by `--seconds` exits 1 with E1432, "the plan did not finish". `--jobs N` parallelizes wrong-version checks deterministically (defaulting to available cores, `--jobs 1` for serial), and `--json` also emits `strength_case` and `strength_summary` records.

`mo test FILE` runs every selected example, promise, test and recovery check, and exits 0 when they pass; each promise runs up to `--calls` generated inputs (200 by default) within `--seconds` (2 by default). Adjacent `*_test.mo` files (underscore suffix only) are black-box boundary test modules: they may only call `expose`d APIs, cannot define `main`, cannot be imported by production modules, are auto-discovered by `mo test`, and can be selected alone with `--black-box`. Add `--receipt [--json]` to emit a deterministic Trust Receipt (verdict, file SHA-256, example/promise/anchor/white-box/black-box/recovery counts, vacuity warnings, VOPR fault counters, and mutation results). Combining `--sim --chaos` enables full VOPR simulation (jitter, reorder, duplicate delivery, crashes, and timer storms) with delta-reduction fault shrinking. `mo test FILE --mutants` is an opt-in diagnostic pass that runs every check with no time limit and then tries mutants of the program (reference 12.6). Add `--changed [--base REF]` to scope `--mutants` to functions modified in Git since `HEAD` (or `REF`). A mutant is one small change to the code of a function in `FILE` or in a program module it imports: a comparison moved to its boundary or negated, `and` swapped with `or`, a `not` removed, `+` swapped with `-` or `*` with `/`, a Bool flipped, or an Int raised by one. A library module's functions get mutants only when you run `mo test --mutants` on that module. Each mutant runs against the checks that ran its function, cheapest first, and is killed when one of them no longer passes or the program no longer starts. Each mutant that survives is an error, E1439, "a mutant survived: no check noticed this change", which names the function, the line and the change, and says when no check runs that function at all. A mutant that does not check is dropped. Before the totals line, a `mutants:` line counts the mutants tried, those killed by each kind of check and at start, those that survived and those dropped; when a check fails, no mutant is tried, and the line says `mutants: did not run: a check did not pass`. With `--json`, the totals carry a `mutants` object (or `null` when checks did not pass), and each mutant tried or dropped is a `mutant` record giving its function, place, kind and change, its `outcome` (`killed`, `survived` or `dropped`), the kind of check that killed it as `by` and that check's full name as `check`. `mo test FILE --mutants --list` runs nothing: after the checks' names it prints each mutant as `mutant FILE:LINE:COLUMN NAME: CHANGE` and each function of those modules as `function NAME: N mutants`, as `mutant` and `function` records with `--json`. `--mutants` takes no selector, `--calls`, `--seconds`, `--max` limit, `--bundle` or `--strength`. `--jobs N` parallelizes checks (and mutant trials) deterministically across worker threads with output in selection order, and `--json --mutants` also emits `mutant_killed`, `mutant_survived` and `mutant_summary` records.

Read `--mutants` for what it is: killing every mutant is a floor on how thoroughly the checks run the code, not evidence that they catch the mistakes agents make. Write checks for the mistakes you expect, and use `--mutants` as a diagnostic lens when auditing coverage rather than adding artificial examples to getters or contorting clean code.

`mo diff [OLD] NEW` checks how a program changed from `OLD` (or Git `HEAD` when only `NEW` is given) to `NEW`: capability authority (including `Files.within`, `ReadFiles.within`, `Files.read_only`, `Network.allow_hosts`, `Command.within` and `Command.allow_programs` narrowings), exposed signatures and actor calls, saved state schema (`migration_required`), and behavioral contracts by running `OLD`'s promises, actor promises and examples against `NEW`. Private helpers and constants in `OLD` that its contracts read are carried along when `NEW` removed or changed them, so a refactoring that deletes private helpers still verifies against `OLD`'s behavioral contract. It fires six Trust Receipt alarms: `spec_deleted`, `spec_relaxed` (running `OLD`'s `forbids` anchors against edited `NEW` promises), `wire_schema_breaking`, `capability_widened` (including widened `mo.toml` dependency `allow` ceilings), `public_api_breaking`, and `migration_unverified` (auto-rehearsed when `--migrate Module.fn` is passed against `--data DIR` or a synthetic initial snapshot). It exits 0 when no alarm fires and every contract passes, 3 when any alarm fires (unless `--allow-alarms` is passed), and 1 when a contract fails or stops. With `--json`, it emits `authority`, `wire`, `state`, `alarm`, `contract` and `contracts` records.

`mo statechart FILE [--actor NAME] [--view Module.fn] [--max-states N] [--max-depth N] [--to-test PATH] [--json]` explores a compiled `actor` or `durable actor`'s reachable state graph over exact VM states, prints a structural-shape Mermaid `stateDiagram-v2` (or custom `--view Module.fn` labels), flags any `promise` violation with its shortest real-code counterexample, and writes a runnable failing regression test with `--to-test PATH`.

`mo bench FILE [FILE_B] [--compare fn_a:fn_b] [--trials N] [--warmup N] [--allow-debug] [--json]` runs release-only anti-lying benchmarks (`--allow-debug` overrides debug-build refusal) enforcing alternating `A/B` trials (`>= 5` per side), black-box anti-DCE sinks, non-`Unit` and non-`Error` returns, `A/B` output equality, non-overlapping `[min..max]` verdicts (`inconclusive` on overlap), and deterministic VM instruction, allocation, and Perceus RC-reuse counters.

The `lib/` folder holds library modules written in Mo, embedded into the `mo` binary so a single `mo` executable runs anywhere without an external `lib/` directory (`--lib DIR` overrides the embedded library with a folder on disk). Core modules such as `List` and `Text` load with your program. `use BTreeMap` loads a key-ordered map, and `use PriorityQueue` loads a min-heap. Modules such as `Command`, `Crypto`, `Date`, `Http`, `Json`, and `Unicode16` also load on demand. `mo check lib/list.mo` and `mo test lib/list.mo` check and test one of them on its own. `lib/list.mo` has `List`'s `map`, `filter`, `filter_map`, `flat_map`, `reduce`, `find`, `any?`, `all?`, `count`, `sort_by`, `sort_by_desc`, `sort`, `min`, `max` and `group_by`, `lib/map.mo` has `Map.update`, `lib/option.mo` has `Option.or_fail` and `Option.map`, `lib/result.mo` has `Result.map` and `Result.map_error`, `lib/file-error.mo` has `FileError.to_text`, `lib/command.mo` is the `Command` module (`use Command`, then `Command.spec`, `Command.replies` and `run`), `lib/crypto.mo` is the `Crypto` module (`use Crypto`), `lib/date.mo` is the `Date` module (`use Date`), `lib/json.mo` is the `Json` module (`use Json`, then `Json.parse`, `to_text` and `pretty`), with lookup by `get`, `at`, `path`, `text_at`, `int_at`, `bool_at` and `list_at`: `reply.text_at("items.0.user.login")` is `Some` of the string there, and `None` when the path is absent or holds another kind of value, and `lib/files.mo` and `lib/read-files.mo` have `walk` for `Files` and `ReadFiles`. `lib/text.mo` provides `pad_left_with` and `pad_right_with`. `lib/bytes.mo` provides byte searches. `Map.contains?` and `Set.contains?` are aliases of `has?`. See reference section 14 for the combinators on `Option`, `Result`, `List`, `Map`, and `Set`. `lib/unicode16.mo` is the `Unicode16` module. After `use Unicode16`, its built-in `graphemes`, `display_width`, `normalize_nfc`, `lowercase` and `uppercase` operations follow Unicode 16.0. `mo test lib/unicode16.mo` tests them. `lib/time.mo` has UTC date and time helpers, with tests run by `mo test lib/time.mo`. The rest of section 14 is still built in. Section 10.5 names what is always in scope.

Import `Url` and `Path` for URI and POSIX path handling, `Cli` for arguments and
subcommands, `Base64`, `Csv`, `Ndjson`, and `Toml` for common data formats,
or `Uuid` for UUIDv4, UUIDv7, and ULIDs. Each module loads on demand.
For typed TOML and NDJSON, use `Toml.decode[Config](text)` and
`Ndjson.decode_as[Record](text)` with the `Json` ability. `Http` accepts
bracketed IPv6 URLs such as `http://[::1]:8080/`.

After `use Unicode16`, `Unicode16.letter?(c: Char) : Bool` tests Unicode 16.0 General_Category L (`Lu`, `Ll`, `Lt`, `Lm`, `Lo`), and `Unicode16.digit?(c: Char) : Bool` tests `Nd` (decimal digits). Neither includes `Nl`, `No` or marks, normalizes, or uses locale tailoring. For example, `text.chars.filter(fn(c) Unicode16.letter?(c) or Unicode16.digit?(c) end)` keeps letters and decimal digits.

After `use Json` (or `use Shop.Account`), a bare `Json` (or `Account`) in a type is the module's own type of that name, as reference 10.3 says: write `fn f(value: Json)`. `Json.Json` means the same type. Write `use Module.Path as Alias` when aliasing an imported module or disambiguating same-named modules across packages. With `mo.toml`, `use` searches the built-in library first, then the importing package's own roots, then its direct dependencies. A dependency key such as `pkg-a` gives the import prefix `PkgA`. `mo deps` resolves Git versions and writes `mo.lock`; checking and running use the local cache. Invalid manifests, missing dependency folders, package cycles, incompatible version streams, ambiguous imports, and undeclared transitive imports are E1110.

Use `Regex` for matching with UTF-8 byte offsets, `Compress` for bounded
decompression and USTAR/PAX archives, and `Tz` for embedded time zones.
Use `Clock.monotonic` for elapsed time. `Files.temp_folder` creates scratch
space under the supplied capability, and `Files.copy` stages the destination
while it copies in chunks. Reference section 14 defines the API and bounds.

`Http.open_stream` uses a 30-second idle timeout and an optional total deadline.
Set these with `idle_timeout` and `total_timeout`. `send` and `collect` decode
gzip and deflate within the response budget. Use `multipart` for form file
uploads. After `use Websocket`, `Websocket.connect(net, url, within)` opens a
`ws://` or `wss://` peer, and `next` returns text, binary, or closed messages.
On Linux, `net.connect_unix(files, path, within)` opens a socket inside `files`.

For binary stdio, use `console.read_line` and `console.read_bytes(count)` on
the same input, and `console.write_bytes(bytes)` to write raw output. Private
environment names in `env.to_map` are redacted in recordings and generated tests.
`Command.spec(program, args).with_stdin(bytes)` supplies input to `run_spec` or
`spawn_spec`. A spawned process accepts `write_stdin(bytes, within)` and
`close_stdin`. `with_env`, `allow_workspace_paths`, and `allow_read_path`
make custom subprocess grants explicit.

After `use Task`, pass a `Processes` capability to `Task.all`, `Task.both`,
`Task.race`, and `Task.map_bounded` for bounded concurrent work. `Task.all` and
`Task.map_bounded` return results in input order. Inline task functions may
capture shareable capabilities; keep single-owner handles (`Mailbox`,
`Connection`, `Files.File`, `Sqlite.Database`, `Command.Process`, `Random`)
local to their owning process. Use `Processes.simulated(seed)` in tests.

## Write this program

Use this shape.

See the corresponding program in the [agent quickstart](agent-guide.md).

The `##` comment documents the module, and the module line names `Greet`. Sections 1 and 2.2.

`greeting` types its parameter and its result. Inside a body, types are inferred from all their uses in it. The body's value is the value of its last line. Section 5.1.

`name` is an `Option`. `Some` and `None` are its cases, and `name or "world"` gives the value inside `Some`, or `"world"` for `None`. Sections 3 and 8.1.

`"Hello, #{name or "world"}!"` inserts the text form of that value. Section 3.4.

`main` lists the capabilities the program needs, here `Args` and `Console`. Sections 11.1 and 11.2.

`examples` sits at the top of the body, then a blank line, then the code. Sections 12 and 12.1.

The `test` uses `Console.fake()`, `Args.of`, and `console.printed`. Sections 12.3 and 12.4.

`args.list.first` calls `first` with no other arguments. This file has no `promise`. Sections 5.4 and 12.2.

## Follow these rules

Write these forms. The section number states the rule.

- Where another language writes `items[i]` or `map[key]`, write `items.get(i)` or `map.get(key)`. `get` returns an `Option`. Sections 3.7 and 3.8.
- Bind a name once with `name = value`. A name is visible from its binding to the end of its block. To assign it again, declare `var name = value` where it is first bound, even when the assignment is inside a loop or a branch. `var xs: List(Int) = []` writes the type when an empty value leaves it open. Sections 6.1 and 6.2.
- Build a changed record with `record with { field: value, ... }`; the other fields keep their values. Section 4.1.
- Match a case or record without binding its fields with a trailing `..`, as in `Some(..)`, `Error(..)` or `Rectangle(width: w, ..)`. Section 7.3.
- Join texts by inserting them into one text, as in `"#{name}: #{score}"`. `+` adds numbers and does not join texts. Section 3.4.
- A list's length is `list.size`. A text's is `text.char_count` or `text.byte_count`. There is no `len` or `length`. Sections 3.4 and 14.
- Add an element with `items = items.append(x)`, and declare `var items` when you assign that name again. Sections 3.7 and 6.2.
- Mo has no exceptions, and there is no "unwrap". Return `Error(...)`, pass it on with `try` or with `x or return Error(...)` when the failure is your own, and handle it with `case`. `x or break` and `x or continue` do the same inside a loop. Where a failure truly cannot happen, write `stop` and the reason. Sections 8.1, 8.2, 8.3, and 8.4.
- Cover every possible value in a `case`. On a choice, a whole arm cannot be `_` or a name, so list the cases. Inside a pattern, `_` or a name may stand for anything. Section 7.2.
- Pass a capability in only as a parameter. Make a fake only in tests, examples, and promises. Sections 11 and 12.4.
- Declare a `struct` or an `enum`. Records have no methods. Put functions in that module. Sections 4 and 5.4.
- To state that a function holds for every input, write a `promise` block with one or more `Bool` lines over the parameters and `result`; a text label after `promise` is optional, and `mo test` fails vacuous promises. Section 12.2.
- When another module needs a name, list it with `expose` and bring the module in with `use`. Section 10.

The program `Shout` in section 1 has no `examples` and no `promise`.

Pass function arguments by position. Only records and cases are built with named fields. Section 5.2.

Read the section for the rule.

- Section 1 is already in the sample as a module and `main`, and indentation carries no meaning.
- Section 2 is files, comments, names, and lines. The sample's opening comment is section 2.2.
- Section 3 is values and types, including the sample's text and lists. Mo never converts between types silently.
- Section 4 is a `struct` or an `enum`.
- Section 5 is recursion, generic functions, and functions as values. There are no default or optional parameters.
- Section 6 is a name bound once, and `var` for a later assignment.
- Section 7 is `if`, `case`, `is`, and loops.
- Section 8 is `Option` and `Result`. The sample uses `Option` and `or`.
- Section 9 is the six abilities (`Equal`, `Hash`, `Order`, `Text`, `Number` and `Json`), `where`, `to_text` on a type with `Text`, and `to_json` / `Json.decode[T]` on a type with `Json`.
- Section 10 is `expose`, `use`, and constants. The sample is one module.
- Section 11 is the capabilities besides `Args` and `Console`, and narrowing a capability.
- Section 12 is examples, promises, and tests. The sample has examples and a test, and no promise.
- Section 13 is commands and done, under the headings below.
- Section 14 is the catalog. Call library functions as that section lists them, through the type.

Section 15 names later work, and it changes no current rule.

The executable grammar in `grammar/mo.y` is the authority. Appendix B summarizes it.

## Run these commands

Source commands take the file of the program's main module. For `mo check` and `mo test`, the nearest `mo.toml` can supply `entry = "src/main.mo"` under `[package]`. Set `mo = ">=0.9.5"` there to require a minimum version. Use `mo format --check FILE...` for a read-only formatting check. A recorded durable actor program can also start from its data folder. `mo check FILE` reports the program's errors, `mo run [--watch] [--schedulers N] FILE [ARGS...]` runs it with the arguments after the file's name (`--schedulers N`, `1..=64`, defaults to available cores), and `mo test FILE` checks its examples, promises, tests and recovery checks. `mo emit FILE -o OUT` writes its bytecode. `mo serve FILE --port N --data DIR [--schedulers N]` runs its `durable actor` (and paired `main` server if declared). `mo format` and `mo fix` rewrite the files they are given.

Duration units accept singular and plural spellings, including `millisecond`.
`mo format` writes `1.minute` and `2.minutes` on direct integer literals, using
their numeric value even in hexadecimal or binary. It preserves other receivers
and qualified function values, such as `n.minute`, `(1).minutes`, and `Int.minute`,
because it does not infer types (reference 3.9).

`mo guide` needs no file. It prints this page. `mo guide --reference` prints the reference.

`mo` exits with status 0 when everything passed, 1 when the program has errors or an example, promise, test or recovery check fails, and 2 for a mistake in the command itself. Once the program runs, `mo run` exits with the program's own status, or 70 after a bug. Section 11.2 states the program's own status. Section 13.2 states that bug. `mo serve` has more statuses, listed under Run a service. `mo replay`, `mo query` and `mo history` exit 0 when the requested result holds, 1 when it does not or a check refused, and 2 for a mistake in the command; `mo query` exits 70 when its function stops, with the report `mo run` prints.

Section 13.4 names the selection flags and the limits.

## Run a durable actor

`mo serve FILE --port N --data DIR [--schedulers N] [--allow-host NAME]` runs the `durable actor` (and paired `main` server if declared) that the program in `FILE` declares. Check two things first:

- `FILE` declares a `durable actor` block (optionally paired with `fn main` serving HTTP/MCP via `HttpServer`, `Web` and `Mcp`). Without one, `mo serve` refuses with E1409. An unreferenced imported `durable actor` does not count.
- `DIR` exists. `mo serve` never creates it, so a mistyped path cannot start an empty store. In a fresh folder, one durable actor uses `DIR/service.sqlite`; multiple actors use `DIR/actors/<Name>.sqlite` (mode `0700` folder, `0600` files). Existing stores stay with their owners when a program adds durable actors, so a folder can contain both layouts. Use `--actor NAME` with offline and admin commands to select an actor. `service.sqlite` is readable only by its owner. Only one `mo serve` can use a `DIR` at a time.
- Folders with legacy `actors.sqlite` snapshots or a recorded `service` program are refused, not reset. Keep the folder and export the saved state with the previous Mo version before migrating.

`--port` takes 0 to 65535. Port 0 picks a free port. `mo serve` listens on 127.0.0.1 by default. `--allow-host NAME` also accepts requests whose `Host` is `NAME`, as a proxy in front of the server sends. A `NAME` without a port means port 80. A malformed `NAME` is E1409, "the server configuration was refused". The flag never changes which saved data the program recovers.

The requests below call this durable actor, saved as `counter.mo`:

```text
module Counter

durable actor Counter
  state Int = 0
  calls add, read

  promise on add
    after == before + amount
    reply == after
  end

  promise on read
    reply == before.to_text
  end
end

## Adds an amount to the count.
fn add(state: Int, _now: Time, amount: Int) : (Int, Int)
  (state + amount, state + amount)
end

## Reads the count.
fn read(state: Int, _now: Time) : Text
  state.to_text
end
```

When it is ready, it prints one line to standard output:

```text
mo serve: listening on http://127.0.0.1:PORT/mcp
```

(When serving a hybrid `durable actor` + `main` program, it prints `mo serve: listening on http://127.0.0.1:PORT`, and public HTTP/MCP endpoints live at the routes `main` registers.)

Send each request with `POST` to that URL. One connection carries one request unless using HTTP/1.1 keep-alive. Use the host `127.0.0.1:PORT`, `localhost:PORT` or the `--allow-host` name. Any other well-formed `Host` gets status 421, and a malformed or missing one gets 400. Start with `initialize`:

```sh
curl -s http://127.0.0.1:PORT/mcp \
  -H 'Content-Type: application/json' \
  -H 'MCP-Protocol-Version: 2025-11-25' \
  -d '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"demo","version":"1"}}}'
```

Send the same headers with each of these bodies (on `Mcp.server` endpoints, use `'Accept: application/json, text/event-stream'` and `'MCP-Protocol-Version: 2025-06-18'`). The first gets status 202 and no body. The last two call a tool:

```json
{"jsonrpc":"2.0","method":"notifications/initialized"}
{"jsonrpc":"2.0","id":2,"method":"tools/list"}
{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"add","arguments":{"amount":"5"}}}
{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"read"}}
```

On standalone durable-actor MCP and `--admin-socket`, an `Int` argument is a JSON string (whereas `Mcp.server` uses native JSON integers), as `tools/list` shows in each tool's `inputSchema`. A tool's reply is in `result.structuredContent`. A failed call has `isError` true and `structuredContent.error.code`, such as `handler_failed` or `store_failed`.

`mo serve` writes one line to standard error for each failure, restart and stop, in exactly these formats:

```text
mo serve: failure: NAME: REASON
mo serve: restart: N of M: REASON
mo serve: stop: REASON
```

`NAME` is the tool or timer that failed, as the source writes it, such as `halt` or `tick`. A bad interval names its timer. A saved message that replay runs and rejects, because its handler failed or its result failed the checksum, names its tool or timer. A record refused before it runs, because it is malformed, out of sequence or from a different program, is `service`. `NAME` is the word `service` when no tool or timer is responsible, as when the state's initial value fails, or the store or saved data fails at startup. `NAME` never holds a colon, and `REASON` is always one line. A store that will not open is E1409 with no `failure` line. A store another process holds, such as a second `mo serve` or a reader of `DIR`, is not E1409: `mo serve` waits up to 10 seconds for it, then prints one `mo serve: could not open saved state at` line and exits 75. `N` is this restart's place among the restarts of the last ten minutes, and `M` is the limit of 3, so `3 of 3` is followed by the stop line. A store failure while the service runs is a `stop` line with no `failure` line. A failure that is a bug adds the report `mo run` would print after its line, except during replay. The report's values can quote these words, so anchor a search as `^mo serve: failure:`. Read journald with `journalctl -o cat`, so each line keeps its start. The lines have no timestamps. These line shapes are stable, and changing one is a breaking change. The words of `REASON` are not stable, so branch on the line's kind, on `NAME` and on the exit status. The token never appears in output, logs or errors.

`mo serve` exits with one of these statuses:

- 0: SIGTERM or SIGINT stopped it. It closes its port, so a new connection is refused, and finishes the open ones first, which their deadlines bound to about 25 seconds.
- 1: the program has errors, or it could not start (E1409).
- 2: a mistake in the command.
- 69: supervision stopped the service. Five failures within a minute restart it, and three restarts within ten minutes stop it. It stays down until a person starts it, as Recover from a stop says.
- 70: it died any other way, such as a failed save, a listener failure or a bug in a module constant. Starting it again is safe.
- 75: another process held the store for the whole wait. Nothing was changed, and starting it again is safe, so a service manager should retry it.

Create the data directory first with `mkdir -p -- DIR`. A missing directory is refused with a command showing the path to create. `DIR` records the canonical source bundle, its digest, and the build and state identities alongside the saved state. The first `mo serve FILE --data DIR --port N` records the program atomically with its initial snapshot. Thereafter `mo serve --data DIR --port N` compiles the recorded program and starts it. Supplying `FILE` requires the same source digest; any source-byte change, including comments, needs an explicit upgrade. Moving the same files does not change their source identity. A new executable build must verify every replayed state checksum before recording its build identity, even if the service image key is unchanged. The previous program identity is retained so failures captured under either build remain attributable. A recorded program that no longer compiles is refused; keep the recording executable for recovery. For bundles using bare filesystem cases, first use the previous executable to activate an intermediate program that preserves the schema and avoids those cases. Verify it with both builds. Restart from the folder on the new build, then activate the qualified source. Qualify `EntryKind.File`, `EntryKind.Folder`, `EntryKind.Link`, `EntryKind.Other`, `FileError.NotFound`, `FileError.NotAllowed`, `FileError.NotText` and `FileError.Failed` in expressions and patterns.

A legacy folder with no recorded program can be adopted when its compiled image matches. For a different image, `--adopt` explicitly permits verified replay. An empty tail verifies zero messages and provides no evidence about changed handler behavior. Adoption is not a substitute for migrating an incompatible state schema.

## Recover from a stop

After status 69, read the `mo serve: failure:` lines and their reports to find the handler that failed. Stop callers that repeatedly send the failing message before restarting.

- Restart the recorded program with `mo serve --data DIR --port N`.
- Check a candidate with `mo check NEW --upgrade-from OLD [--actor NAME] [--migrate Module.function] [--json]`. `OLD` can be a standalone source file or a stopped data folder. Use the folder after a prior migration so the check can read its recorded source and validated generated declarations. The check does not write to the folder. Exit 0 means the source and migration signature checks passed; it does not mean a migration ran over the folder's state.
- With the server stopped, run `mo serve NEW --data DIR --port N --upgrade [--actor NAME] [--migrate Module.function]`. For a program with multiple durable actors, pass `--actor NAME`; the other actors continue to use their recorded programs and the candidate must keep their call interfaces compatible. Matching saved schemas need no migration. A changed schema needs a pure, non-generic function taking exactly one old state and returning exactly the new actor state. Import generated old declarations from `UpgradeOld`; they come from the recorded program, never a candidate disk module. Changed access clauses are refused.

When checking against a stopped folder or replaying a previous generation during upgrade, Mo skips type checking the recorded application's top-level `test` bodies. Imports in modules with those tests still resolve, but unused imports there cannot be diagnosed reliably. The old functions, actor handlers, examples and promises must still check for replay. If replay is required and the old code no longer compiles, E1429 includes the compiler diagnostic. Use the previous runtime to upgrade to source that works with both libraries before switching runtimes. Ordinary restarts, explicit source comparisons and the candidate keep their full checks.

The checked restart runs the same checks as a push, refusing a failure with E1433 and an unfinished plan with E1432. Every refusal leaves the old program active. The checked restart replays the old state, runs the migration within restart budgets, validates the result and records the new program and snapshot in one activation transaction. A refused migration leaves the old program and state authoritative. After a successful activation, folder-only startup runs the new program without rerunning the migration. Generated old declarations needed to compile it are retained with the program separately from its source identity, including across later tool-only upgrades. Use it for a migration the live budget refuses.

To keep the application independently checkable, put `module V2` in a separate file outside its import graph. Import `UpgradeOld` there and import the candidate module exposing the new state and its constructor. The migration resolves imports from the candidate program root, including helpers used only by the migration. Omit actors and `main` from this file.

```sh
mo check main.mo --upgrade-from old/main.mo --migrate-file migrations/v2.mo --migrate V2.migrate
mo push main.mo --admin-socket service.sock --migrate-file migrations/v2.mo --migrate V2.migrate
```

The same flag pair works with `mo diff`, `mo rehearse` and `mo serve --upgrade`. The migration source becomes part of the candidate digest. After activation restart with `mo serve --data DIR --port N` even if the migration file has been deleted. Keep the recorded bundle and its compilation context for offline rehearsal.

Source-only `mo check` and `mo test` do not automatically load a recorded program's generated `UpgradeOld` declarations. Use a data-folder base for upgrade checks. `mo replay --failure ID --data DIR` without `FILE` replays a failure under the program the folder retained for it, chosen by image key, build and schema, with its generated declarations. When retained programs with different sources match, it refuses with E1431; give `FILE` then.

## Upgrade a running service

Start the server with an operator Unix domain socket: `mo serve --data DIR --port N --admin-socket PATH`. The socket is created with mode `0600` so OS filesystem permissions authenticate operator access; public HTTP (`--port N`) never exposes `mo-*` views or upgrade tools.

On the host, or through an SSH Unix-socket forward (`ssh -L ./admin.sock:/run/service/admin.sock`), run `mo push NEW --admin-socket PATH [--actor NAME] [--base DIGEST] [--migrate Module.function] [--force-purge] [--json]` (passing `--actor NAME` when multiple durable actors exist). When `--base` is omitted, `mo push` reads the active program's source digest from `mo-overview`; a push naming a stale `--base` is refused with E1416 naming the active digest. The push uploads the source bundle, which the host compiles in a child process while it keeps serving. A second child process runs every promise, actor promise, example and test in the modules the bundle carries under a fixed plan: 200 inputs per function promise and 1,000 sequences per actor, with no clock cutting any check short: only the whole run's limits, 120 seconds of CPU and 180 seconds in all, stop it. A failure is refused with E1433, naming the failing item, and a plan that does not finish with E1432. Otherwise the host checks the candidate against the running actor as the checked restart does, migrates the current state under the live budget (1,048,576 work units, 32 MiB), and activates it between two messages in one transaction, promoting the new bytecode generation in the two-version `CodeServer`, notifying live `old` processes with `Process.CodeSwap` (which upgrade in place via `Process.swap` or drain cleanly via `Process.code_upgraded?` — stdlib `Web.PubSub` swaps in place across compatible event schemas and exits cleanly on incompatible swaps, while `Web.JobPool`, `Supervisor`, and `kits/worker-pool` drain in-flight work and exit cleanly without requiring `--force-purge`), and reusing the open `HttpServer` listener with zero dropped requests. If an overlapping `mo push` arrives while `old` processes are still pinned, the server drains up to `MO_LIMIT_UPGRADE_DRAIN_MS` (5 seconds) and either refuses listing the pinned `ProcessId`s or, when `--force-purge` is passed, terminates remaining `old` processes with `Process.CodePurged`. Queued calls continue under the new program in order; a queued call to a handler the candidate removed or retyped is answered with the runtime error `removed_by_upgrade` and has no effect; a queued tick of a removed timer is dropped. Timers keep their next due time by name. Exit 0 means the server runs the candidate; the report gives the activation `ordinal`. Pushing the active program again reports `already active` and changes nothing, so a push whose reply was lost is safe to repeat. Exit 1 means a refusal or client failure; exit 2 means invalid command usage or base digest. A refusal names its E14xx code and leaves the old program serving. After activation there is no rollback: a fault in the new program is fixed by another push or, with the server stopped, a checked restart.

The compile children run confined where the host can confine them: Linux with Landlock ABI 3 or later (kernel 6.2) and seccomp. Each child reads only the `mo` executable, `lib/`, the system libraries and its inputs, writes only its own folder, opens no socket and signals no other process. On a host that cannot confine, such as macOS, `mo serve` accepts no upgrade: started with `--admin-socket`, it prints `mo serve: upgrades: refused, because this host cannot confine the compile children; --unconfined accepts upgrades unconfined` on standard error, and a push, or `mo serve NEW --upgrade` with changed source, is refused with E1438. Add `--unconfined` to accept upgrades there anyway. The start line is then `mo serve: upgrades: the compile children are not confined (--unconfined)`, a JSON report adds `"confined":false`, and a text report adds the line `the compile children were not confined (--unconfined)`. Where the host can confine, `--unconfined` changes nothing.

Initialize returns an `MCP-Session-Id`. On standalone durable actor MCP or the Unix admin socket, a client that sends it on `GET /mcp` with `Accept: text/event-stream` receives `notifications/tools/list_changed` after each activation; each session has one stream, and a new GET replaces it. Notifications are not a durable log: a reconnecting client calls `tools/list`. POST calls work with or without the session header.

If a checked restart is refused and the program cannot be repaired within those checks, use the fresh-folder fallback. Start the old program on the old `DIR`, read what you need through its tools, and stop it. Start the fixed program on a new, empty `DIR` and send that data to its tools. State that no tool returns stays behind, so keep the old source, executable and data folder.

## Operate through an admin socket forward

When operating a remote server over SSH Unix-socket forwarding (`ssh -L ./admin.sock:/run/service/admin.sock`), you can call operator views, push with `mo push`, query live state or failures directly with `mo query FILE FUNCTION --admin-socket ./admin.sock [--actor NAME]`, fetch an export with `mo fetch` (`[--actor NAME]`), and replay or query a fetched export with the same `mo` build and the deployed source. `mo history`, replay and query on the data folder, the journal's failure reports, and anything after the server stops need shell access on the host.

## Work in this loop

Follow these steps.

1. Write the program. When a function has `examples` or a `promise`, put each block at the top of the body, then a blank line, then the code. Add a `test` in the same file when you check a scenario. Section 12.
2. Run `mo format` on those files.
3. Run `mo check FILE`. It reports each error it finds, in source order. Fix every error it reports before you run `mo check` again, not only the first. Handle E1103 and E1150 as Know this build says.
4. Run `mo fix FILE` when `mo check` shows a fix. When an error shows more than one fix, choose one and make that edit yourself. Appendix A.
5. Run `mo test FILE` only once `mo check` reports no errors but those Know this build names. While the program has other errors, `mo test` runs nothing and prints the same errors `mo check` does. Run `mo test FILE` until the examples, promises, tests, and recovery checks pass. Use `mo test FILE --mutants` when you want to audit which code changes your checks do not yet notice (E1439).
6. Run `mo run FILE` only when the task needs a running program.

If a command exits 1 for a reason that Know this build names, follow its instructions above, and continue. Section 13.4 describes `--json`.

## Stop when the task is done

The task is done when the program is the v0.8 Mo the reference describes for what it computes, including the specs and tests that behavior needs, and you have run the loop steps this build implements.

On a complete toolchain, `mo format`, `mo check`, and `mo test FILE`, with no selector or limit, exit 0. Run `mo run` when the task is a running program.

On this build, accept a remaining diagnostic only when Know this build names it: E1103 or E1150 on a form the reference requires and offers no other way to write the same behaviour, or E1400 on a promise whose inputs `mo test` cannot build. Deleting a required spec, promise or capability to silence a diagnostic leaves the task undone. Deleting a promise because `mo test` returns E1400 leaves the task undone.

E1408 is also an expected build limitation when `mo run` targets a `durable actor` entry module. Use `mo serve` to run it. Use `Actor` in tests for scheduling and persistence, `Web.handle` / `Mcp.handle_json` / `HttpServer.fake()` for HTTP and MCP handlers, or test ordinary handlers directly for their value logic. `Actor` provides no networking or deployment.

Where the reference says nothing, do not add a rule, and do not fill that silence from the architecture or from `formal/TRANSLATION.md`.

Section 12 shows the form of a spec. When the task is a program, read section 11.2 for `main`'s result and the program's exit status.

### Fetch a private state artifact on the service host

Run `mo fetch --admin-socket /run/service/admin.sock [--actor NAME] --export state --out state.moex`
on the host running the persistent server, or through an SSH Unix-socket forward. The destination must not exist (including a symlink).
The command connects over the Unix domain socket without proxy or redirect handling.
It verifies one complete export generation and publishes a mode-0600 artifact. A failed or
interrupted attempt removes its temporary file; retry creates a new generation. The largest
state requires 2049 pages, about 103 seconds at the service's call rate limit. The largest
failure pair requires 2176 pages, about 109 seconds.
Pin creation, reading the final page (which releases the pin), and publishing the verified local
file are separate events. Repeated creation may observe different state. Use `mo-failures` to
list retained diagnostics and `--export failure ID` to fetch a retained failure pair with the same
verification and private-file publication rules.

### Diagnose a failure offline

These commands run on the service host and start no service. Run them as the service's user, or
first copy the whole stopped data folder, including any `service.sqlite-journal` beside the
database. Never copy `service.sqlite` alone.

`mo history DIR [--actor NAME]` shows what a stopped data folder holds, and runs no Mo code and no timer. It
shows the last snapshot "as of sequence S, K later messages not applied", the log tail's
sequence, handler index, arrival and argument sizes, and each retained failure with its build and
whether this build can replay it. The log keeps a handler's index, not its name, so a tail entry
says "name not recorded in the log". Messages before the snapshot are gone, so a message missing
from the tail may still have run. A store from before failure capture says "this store predates
failure capture". `mo history` refuses at once, with its own message, a folder a running service
owns, a folder it cannot read, and a folder with no saved data. A journal left by an unfinished
write needs a rollback: run it again as the folder's owner with `--recover`, which writes
database pages but changes no record.

`mo replay FILE --failure ID --data DIR [--actor NAME]` runs the failed handler again on its recorded state,
arrival time and arguments; `--export failure.moex` reads a fetched artifact instead of `DIR`. It
prints the original message, the pre-call state, the recorded and offline signatures and the
regenerated stack with the top frame's variables. `FILE` must be the untouched source the service
ran, so use the deployed `/opt/mo/$SHA` tree: any byte change, a comment or `mo format` included,
changes the program identity and is refused. Replay also needs the `mo` executable that recorded
the failure: `mo history` shows each record's build digest, and
`sha256sum /opt/mo/*/target/release/mo` finds the executable with that digest. Records from a
build without `mo replay` cannot be replayed. The
outcome is `reproduced` (exit 0), or `different`, `not_reproduced` or `refused` (exit 1). A memory
failure that depended on arguments queued in the mailbox does not recur offline, and the outcome
says so.

To check a fix, copy the program's folder, edit the copy, and add `--fix COPY/main.mo`. Both
programs are checked before anything runs, so a fix that changes the state type, or the handler's
name, kind, arguments or result shape, is refused. The original replays first, then the revised
handler runs on the same inputs and budgets. The verdict is `verified` (exit 0) only when the
original reproduced and the revision succeeded within the recorded budgets; otherwise it is
`not_fixed`, `unverified` or `refused` (exit 1). `verified` says the failure is gone, not that the
revision does the right work: the revised outcome shows its reply kind and whether the state
changed.

`mo query FILE FUNCTION --export state.moex` (or `--admin-socket PATH`) runs a function of yours over an exported or live state:
`FUNCTION(state)`. `mo query FILE FUNCTION --failure ID --data DIR` (or `--export failure.moex` or `--admin-socket PATH`)
runs it over a failure's inputs: `FUNCTION(state, time, arguments...)` in the handler's order.
`FUNCTION` is a function of `FILE`'s main module, or `Module.name`, exposed or not. `FILE` may add
functions or modules to the deployed program, but the state type must not change, and the input
must come from this `mo` build. The function is not generic (E1410), holds no capability or
function in its parameters or result (E1411), takes the selected durable actor's state type first (E1412)
and then exactly the inputs above (E1413). A query runs under `--max-work N` instructions, by
default 1073741824, and `--max-heap`, `--max-stack` and `--max-depth` as `mo run` does; a query
that stops on one exits 70 with a report that names the limit. The result prints as structural
text, or as JSON with `--json`.

`--recover` on `mo replay` and `mo query` means what it means on `mo history`: run as the
folder's owner, it rolls back a journal left by an unfinished write, which writes database pages
but changes no record. It goes with `--data DIR`, never with `--export`.

A refusal prints one `mo replay: refused: CHECK: ...` line, or `mo query: refused:`, naming what
differs with its recorded and found values, and exits 1. No handler or query function runs
before every check passes. The checks run in a fixed order: the input, its build, the program and its
handler, the types, then a fix and the budgets; only the first that fails is named. `mo query`
does not check the program. `CHECK` names are stable; the words after them are not, so branch
on `CHECK`.

| `CHECK` | What differs | What to do |
| --- | --- | --- |
| `format` | The artifact or record cannot be read, is not a regular file, or its state does not belong to its message | Fetch the artifact again, or copy the stopped folder again |
| `kind` | A state export given with `--failure`, or a failure without it | Fetch the other kind, or add or drop `--failure ID` |
| `folder` | The data folder cannot be read, as `mo history` would say | Read its message; `--recover` for a journal |
| `failure` | No record with that ID: the folder lists the IDs it keeps, an artifact holds another | Pick a listed ID from `mo history DIR` |
| `build` | Another `mo` build recorded it, or the record names no build | Run the `mo` whose digest `sha256sum` matches |
| `program` | `FILE` is not the untouched deployed source, or declares no service | Use the deployed `/opt/mo/$SHA` tree |
| `handler` | `FILE`'s service has no handler of the recorded name, kind and arguments; for `mo query`, also no service | Use the deployed source, or keep the handler in `FILE` |
| `run` | No memory for the checks | Free memory and run again |
| `state_schema` | `FILE`'s state type differs from the recorded state's | Keep the deployed state type in `FILE` |
| `argument_schema` | A handler or query argument's type differs from the recorded one | Match the handler's argument types |
| `revised_program` | `REVISED` does not compile (its diagnostics come first) or declares no service | Fix it until `mo check REVISED` passes |
| `revised_state_schema` | The fix changes the state type | Keep the state type |
| `revised_handler` | The fix renames the handler or changes its kind, result shape class or arguments | Keep the handler's name and shape |
| `budgets` | The record's budgets differ from this build's, so it is damaged or crafted | Copy or fetch the record again |

Parse `--json`, not text: a text refusal goes to stderr, and `--json` writes every record to
stdout. `--json` writes a version record, one record per outcome (`original`, `revised`, `query`
or `history`), and a totals record whose `status` is the exit status. The fields to branch on are
`outcome` on `original` (`reproduced`, `different`, `not_reproduced`, `refused`) and on `query`
(`returned`, `refused`, `stopped`, with `limit` naming the limit); `verdict` on `revised`;
`refusal.check`, `refusal.recorded` and `refusal.found` on a refused check; `run.status` and
`note` on `original`, where `note` is non-null only when a memory failure did not recur; and, on
`history`, `folder` (`ok`, or why not, as `owned` or `recovery_required`), each failure's `id`
and `replayable_here`.

### Rehearse an upgrade offline

`mo rehearse --artifact EXPORT --old-bundle OLD --candidate NEW
[--actor NAME] [--migrate Module.function] [--context OLD.mocc] [--json]` reads a state export
and two `.mo` source files or canonical MOSB source bundles. The export must come from this exact
build; OLD must compile to its recorded program, service and saved schema.
For a program retaining an earlier migration body, supply its recorded MOCC
compilation context with `--context`; original source identity remains separate.
The candidate uses the same typed comparison and migration runner as checked
restart, with the smaller live migration work and heap limits. Exit 0 means
"would be accepted" for this snapshot; exit 1 means refusal. The JSON report
includes `rehearsal: true`, `accepted: false` and `state_valid`.
Rehearsal is not upgrade acceptance. It writes no export or service data and
opens no data folder; compilation uses temporary scratch files. A future live
upgrade must repeat admission against the then-current service state.
