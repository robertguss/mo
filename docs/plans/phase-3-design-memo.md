# Design Memo: Phase 3 — Thin `HttpServer` Brick & Pure-Mo Web / Arvo (Milestones `3.1`–`3.3`)

**Status:** APPROVED by Robert (Governance Gate passed; ready for implementation after Phase 2 lands).
**Authority:** Implements Decision 3 of [CONSTITUTION.md](../CONSTITUTION.md) and Phase 3 (`3.1`–`3.3`) of [ROADMAP.md](../ROADMAP.md).

---

## 1. Problem It Solves

Today Mo's web story is split across ~18,200 lines of compiler-hardcoded DSL machinery and hardcoded Rust server sprawl:
- `api ... end` compiler syntax, typechecking, lowering, and `ApiTest` magic ([crates/mo-check/src/apis.rs](../../crates/mo-check/src/apis.rs), [crates/mo-lower/src/apis.rs](../../crates/mo-lower/src/apis.rs), [grammar/mo.y](../../grammar/mo.y)).
- Hardcoded Rust HTTP, telemetry dashboard, WebSocket hub, SSE broker, outbound SSE relay, and job queue code in [crates/mo-service/src/](../../crates/mo-service/src/lib.rs) (`api_server.rs`, `api_admin.rs`, `ws_hub.rs`, `sse_broker.rs`, `sse_relay.rs`, `websocket.rs`, `client_stream.rs`).
- Effect-smuggling response wrappers in [lib/api.mo](../../lib/api.mo) (`Effect` carrying `WebSocketUpgrade`, `SseSubscribe`, `SsePublishEffect`, `SseRelayEffect`, `SpawnJob`).
- A subtle recursive `$ref` bug in existing `Json.schema[T]()` ([crates/mo-lower/src/abilities.rs](../../crates/mo-lower/src/abilities.rs)), which emits `"$ref": "#/$defs/<Name>"` without emitting `"$defs"`.

Phase 3 replaces all ~18,200 LOC of compiler/Rust web sprawl with **one thin, capability-confined `HttpServer` transport brick** plus **100% pure-Mo web libraries** (`lib/web.mo`, `lib/mcp.mo`, and migrated `packages/arvo/`) running on top of Phase 2 BEAM processes.

---

## 2. Locked Design Choices (Ratified)

1. **Thin `HttpServer` transport capability & clean `mo run` / `mo serve` split:**
   - Root capability `HttpServer` granted to `main`, narrowable via `http.allow_bind(host, port)`. TLS takes PEM bytes (`Option(TlsConfig)`) read via `ReadFiles` (never bypassing `Files` confinement).
   - `listener.serve(processes, fn(exchange) ... end)` hands each accepted connection's `Exchange` directly and exclusively to a freshly spawned Phase 2 process — preserving Phase 2's single-owner handle confinement by construction.
   - `HttpServer.fake()` provides zero-socket in-memory HTTP, streaming, SSE, and WebSocket execution for `mo test`.
   - Standalone web apps run under **`mo run`** (with `mo run --watch` for local reload). Durable-actor services run under **`mo serve --data DIR`** (which also runs `main` alongside durable actors for hybrid services like `services/task-queue`, draining/restarting `main` on `mo push`).
2. **Two tight stdlib modules (`lib/http-server.mo` + `lib/web.mo`) + full-stack `packages/arvo/` on top:**
   - `lib/http-server.mo`: minimal transport bindings, `Request`/`Response` (zero `effects` smuggling), streaming bodies, SSE writer, RFC 6455 `WebSocket`, `HttpServer.fake()`.
   - `lib/web.mo`: 100% pure-Mo composable `Web.Router`, `scope`, plain-function middleware, CORS, `ReadFiles`-confined static asset server (ETag/304/immutable cache headers), exhaustive `case` error-to-status helpers, `Web.PubSub(Msg)`, and OpenAPI 3.1 generation.
   - `packages/arvo/`: keeps its 12 full-stack modules (`Inertia`, `Session`, `Cookie`, `Csrf`, `Flash`, `Form`, `Changeset`, `Auth`, `Audit`, `Migrations`, `Jobs`, `WebTest`), migrating imports from `Api` to `HttpServer` + `Web`.
3. **Fix `Json.schema[T]()` + FastAPI-style OpenAPI 3.1 + pure-Mo `lib/mcp.mo` (explicit input structs, zero reflection magic):**
   - Fix `derive_json_schema` in `mo-lower` to emit valid JSON Schema 2020-12 / OpenAPI 3.1 `"$defs"` on recursive/nested types.
   - Typed routes (`post_json[In, Out, Err]`, etc.) in `lib/web.mo` auto-capture `Json.schema[In]()` / `Json.schema[Out]()`, decode strictly, map errors exhaustively, and serve `GET /openapi.json` + `GET /docs`.
   - `lib/mcp.mo` implements MCP-over-HTTP JSON-RPC 2.0 (`initialize`, `ping`, `tools/list`, `tools/call`) in ~250 LOC of pure Mo using explicit input structs.
4. **Process-backed hubs/jobs & one-wave hard deletion (zero shims):**
   - `Web.PubSub(Msg)` (supervised Phase 2 process + `Process.monitor` pruning) replaces `ws_hub.rs` and `sse_broker.rs`.
   - Pure-Mo `Http.open_stream` -> `HttpServer.SseStream` replaces `sse_relay.rs` and deletes `NETWORK_AUTHORIZE_RELAY_RAW`.
   - Supervised Phase 2 workers + `Arvo.Jobs` replace `api` `job` syntax and `SpawnJob`.
   - Delete `api` keyword/grammar, `apis.rs`, `ApiTest`, `lib/api.mo`, `api_server.rs`, `api_admin.rs` (`--inspector`), old `api_server` `--record` glue, and migrate `packages/arvo/`, `examples/arvo-starter/`, and all 6 `services/*` in one wave.

---

## 3. Architecture Overview

```mermaid
flowchart LR
    Client["HTTP / TLS / WS / SSE Client"] --> Brick["crates/mo-host HttpServer Brick (rustls, HTTP/1.1, WS RFC 6455, SSE framing)"]
    Brick -->|"listener.serve(processes, handler)"| Proc["Phase 2 Process per Connection (Isolated Heap + Exclusive Exchange)"]
    Proc --> Router["lib/web.mo (Pure-Mo Router, Middleware, Static ReadFiles, OpenAPI 3.1)"]
    Router --> Arvo["packages/arvo (Inertia, Session, Csrf, Form, Jobs)"]
    Router --> Mcp["lib/mcp.mo (JSON-RPC 2.0 MCP over Json.schema[T]())"]
    Proc <-->|"Pid / monitor"| PubSub["Web.PubSub(Msg) Process (WS Rooms & SSE Fan-out)"]
    Mcp --> Durable["durable actor via mo-service ActorBackend (optional under mo serve)"]
    Fake["HttpServer.fake() (Zero Sockets)"] -->|"Same Exchange / WS / SSE API"| Proc
```

### Target `.mo` Ergonomics

```mo
use HttpServer
use Web
use Mcp
use Process

struct PayInput
  expected_version: Int
  reason: Option(Text)
end

fn app_error(err: Routes.AppError) : HttpServer.Response
  case err
    Routes.Unauthenticated: HttpServer.json_status(401, {"error": "unauthenticated"})
    Routes.Forbidden: HttpServer.json_status(403, {"error": "forbidden"})
    Routes.BillNotFound(id): HttpServer.json_status(404, {"error": "bill #{id} not found"})
    Routes.VersionConflict(id): HttpServer.json_status(409, {"error": "conflict #{id}"})
    Routes.BadUpload(reason): HttpServer.json_status(422, {"error": reason})
    Routes.ServerFailed(reason): HttpServer.json_status(500, {"error": reason})
  end
end

fn build_router(db: Sqlite.Database, files: ReadFiles, clock: Clock, env: Env, hub: Pid(HubMsg)) : Web.Router
  Web.router()
    .static_dir("/assets", files.within("public/assets"))
    .get("/login", fn(req) Web.to_response(Routes.show_login(req, db, files, clock, env), app_error) end)
    .scope("/bills", fn(r)
      r.wrap(require_member(db, clock, env))
       .post_json[PayInput, Routes.Bill, Routes.AppError](
         "/:id/pay",
         summary: "Mark a bill in-flight",
         on_error: app_error,
         handler: fn(req, input) Routes.pay_bill(req, input, db, clock) end
       )
    end)
    .sse("/events", fn(req, sse) stream_hub_events(req, sse, hub) end)
    .mount_openapi(title: "Household Bills", version: "1.0.0")
end

fn main(http: HttpServer, processes: Processes, sqlite: Sqlite, files: ReadFiles, clock: Clock, env: Env) : Unit
  db = sqlite.open("starter.sqlite") or stop "db open failed"
  hub = Web.start_pubsub(processes) or stop "pubsub failed"
  router = build_router(db, files, clock, env, hub)
  listener = http.listen(HttpServer.config("127.0.0.1", 8080)) or stop "listen failed"
  _ = listener.serve(processes, router.exchange_handler)
end
```

---

## 4. Detailed Plan by Milestone (3 Ordered Verified Slices)

### Milestone `3.1` — Thin Capability-Confined `HttpServer` Transport Brick `[GATE]`

#### Surface Types & Contracts (`crates/mo-def/defs/hostops.def`, `lib/http-server.mo`)
- **Built-in capability & handle types (zero new keywords, zero `*_raw` hostops):**
  - `HttpServer` (root capability, arity 0 — granted to `main`, narrowable via `allow_bind`, fakeable via `HttpServer.fake()`).
  - `HttpListener` (single-owner listener handle bound to a port/TLS config; `serve` hands per-connection `HttpExchange` to freshly spawned Phase 2 processes).
  - `HttpExchange` (single-owner handle for one HTTP/1.1 connection/exchange — forbidden across `processes.spawn` and inside messages).
  - `HttpBodyReader` (streaming request body reader with `next_chunk(max_bytes, timeout)`).
  - `HttpBodyWriter` (streaming chunked HTTP response writer).
  - `HttpSseStream` (typed SSE event writer with `send(event, id, data)` and `ping()`).
  - `HttpWebSocket` (typed RFC 6455 server WebSocket reusing `mo_host::websocket` framing: `receive(timeout)`, `send_text`, `send_bytes`, `ping`, `close`).
- **`lib/http-server.mo` pure-Mo data & error types:**
  - `struct Config(host: Text, port: Int, tls: Option(TlsConfig), max_body_bytes: Int, idle_timeout: Duration)`
  - `struct TlsConfig(cert_pem: Bytes, key_pem: Bytes)`
  - `struct Request(method: Text, path: Text, query: List((Text, Text)), headers: List((Text, Text)), body: Bytes, params: Map(Text, Text), remote_addr: Text)`
  - `struct Response(status: Int, headers: List((Text, Text)), body: Bytes)`
  - `struct SseEvent(event: Option(Text), id: Option(Text), data: Text)`
  - `enum ServerError`: `BindDenied(host: Text, port: Int)`, `AddressInUse(host: Text, port: Int)`, `InvalidTls(reason: Text)`, `TooManyConnections`, `BodyTooLarge(limit: Int)`, `Timeout`, `ProtocolError(reason: Text)`, `AlreadyResponded`, `Closed`, `Io(reason: Text)`
  - `enum WsMessage`: `Text(Text)`, `Bytes(Bytes)`, `Closed(code: Int, reason: Text)`
- **Hostops (`crates/mo-def/defs/hostops.def`, all returning typed `Result` enums — zero `*_raw`):**
  - `HTTP_SERVER_ALLOW_BIND`, `HTTP_SERVER_LISTEN`, `HTTP_SERVER_FAKE` (spec-only), `HTTP_SERVER_FAKE_DISPATCH`, `HTTP_SERVER_FAKE_OPEN_SSE`, `HTTP_SERVER_FAKE_OPEN_WS`.
  - `HTTP_LISTENER_PORT`, `HTTP_LISTENER_SERVE`, `HTTP_LISTENER_CLOSE`.
  - `HTTP_EXCHANGE_REQUEST`, `HTTP_EXCHANGE_BODY_READER`, `HTTP_EXCHANGE_RESPOND`, `HTTP_EXCHANGE_START_STREAM`, `HTTP_EXCHANGE_START_SSE`, `HTTP_EXCHANGE_UPGRADE_WS`.
  - `HTTP_BODY_READER_NEXT`, `HTTP_BODY_WRITER_WRITE`, `HTTP_BODY_WRITER_FINISH`.
  - `HTTP_SSE_SEND`, `HTTP_SSE_PING`, `HTTP_SSE_CLOSE`.
  - `HTTP_WS_RECEIVE`, `HTTP_WS_SEND_TEXT`, `HTTP_WS_SEND_BYTES`, `HTTP_WS_PING`, `HTTP_WS_CLOSE`.
- **Named transport limits (`crates/mo-def/defs/limits.h`):**
  - `MO_LIMIT_HTTP_SERVER_LISTENERS = 16`
  - `MO_LIMIT_HTTP_SERVER_CONNECTIONS = 1024`
  - `MO_LIMIT_HTTP_SERVER_HEADER_BYTES = 32768`
  - `MO_LIMIT_HTTP_SERVER_HEADERS = 128`
  - `MO_LIMIT_HTTP_SERVER_BODY_BYTES = (16 * 1024 * 1024)`
  - `MO_LIMIT_HTTP_SERVER_KEEPALIVE_REQUESTS = 100`
  - `MO_LIMIT_HTTP_SERVER_HEADER_TIMEOUT_MS = 15000`
  - `MO_LIMIT_HTTP_SERVER_IDLE_TIMEOUT_MS = 30000`
  - `MO_LIMIT_HTTP_SERVER_TLS_HANDSHAKE_MS = 10000`
  - `MO_LIMIT_HTTP_SERVER_WS_MESSAGE_BYTES = (1 << 20)`
- **Confinement & capability rules (`crates/mo-check/src/{captures,ceilings}.rs`):**
  - `HttpServer` is shareable across `processes.spawn` (attenuated via `allow_bind`).
  - `HttpListener`, `HttpExchange`, `HttpBodyReader`, `HttpBodyWriter`, `HttpSseStream`, and `HttpWebSocket` are single-owner handles forbidden across `spawn` and inside `Pid(T)` messages.
  - Package ceiling `HttpServer` gates all 7 types; `allow = []` packages cannot listen or touch server handles.
- **Rust implementation (`crates/mo-host/src/http_server.rs`):**
  - HTTP/1.1 keep-alive & chunked transfer encoding, `rustls` TLS from PEM bytes, streaming request/response chunks, RFC 6455 upgrade & framing via existing `mo_host::websocket`, SSE wire formatting with CR/LF injection protection, all executed on Phase 2's bounded I/O pool so blocked sockets yield cleanly without starving other Mo processes.
  - `HttpServer.fake()` runs the identical `Exchange`/`SseStream`/`WebSocket` state machine over in-memory bounded channels with zero OS sockets (compatible with Phase 2 VOPR deterministic simulation).

---

### Milestone `3.2` — `Json.schema[T]()` Fix & Pure-Mo Web / OpenAPI / PubSub / Jobs / MCP Core `[GATE]`

1. **Fix & verify `Json.schema[T]()` (`crates/mo-lower/src/abilities.rs`, `lib/json.mo`):**
   - Fix recursive & nested data types so any `"$ref": "#/$defs/<Name>"` emits a complete top-level `"$defs"` object mapping each referenced type name to its schema (valid Draft 2020-12 & OpenAPI 3.1.0).
   - Add round-trip conformance tests proving every `Json`-capable Mo type's `Json.encode(v)` validates against `Json.schema[T]()`.
2. **Pure-Mo Web Core (`lib/web.mo`, zero hostops):**
   - Composable `Web.Router`: `get`, `post`, `put`, `patch`, `delete`, `scope`, `:param` / `*tail` path params, typed path/query parsers, automatic `404` & `405` + `Allow`, `ws` and `sse` streaming route mounts.
   - Plain-function middleware (`wrap`), CORS (`Web.cors`), `ReadFiles`-confined static file handler (`static_dir` with ETag, `If-None-Match` -> `304`, immutable `Cache-Control`, traversal denial).
   - Exhaustive `case` error-to-status lifting (`Web.to_response`, `Web.map_errors`).
   - FastAPI-style typed routes (`get_json`, `post_json`, `put_json`, `patch_json`, `delete_json`) capturing `Json.schema[In]()` / `Json.schema[Out]()` and serving `GET /openapi.json` (OpenAPI 3.1.0) + `GET /docs` (interactive HTML docs).
   - `Web.PubSub(Msg)`: supervised Phase 2 process mapping topics -> subscriber `Pid(Msg)` sets, auto-pruning dead clients via `Process.monitor`.
3. **Pure-Mo MCP-over-HTTP (`lib/mcp.mo`, zero hostops):**
   - `Mcp.server(name, version)` + `.tool[In, Out, Err](name, description, handler)` + `Mcp.http_handler(server)`.
   - Handles JSON-RPC 2.0 `initialize`, `ping`, `tools/list` (with `inputSchema` & `outputSchema` from `Json.schema`), and `tools/call` (strict decode via `Json.decode_strict[In]`, structured output, `isError` on domain error).
   - Works identically over `durable actor` handles, `Sqlite`, or pure functions; testable with zero sockets.
4. **Pure-Mo Background Job Workers:**
   - Ephemeral worker pools built with Phase 2 `Supervisor` + `Processes`.
   - Durable SQLite job worker helper built on [packages/arvo/src/jobs.mo](../../packages/arvo/src/jobs.mo) (`Arvo.Jobs.drain_once` inside a supervised Phase 2 process).

---

### Milestone `3.3` — Delete `api ... end` Compiler DSL & `mo-service` Web Sprawl + One-Wave Migration `[GATE]`

#### Deletions (Zero Compatibility Shims, Zero Vestigial Traces)
- **Grammar & Frontend:**
  - Remove `%token API "api"` and all `api_decl` / `api_clause` / `api_route` / `api_scope` / `api_mcp` / `api_wrap` rules from [grammar/mo.y](../../grammar/mo.y) and `crates/mo-syntax/` (`api` becomes an ordinary identifier again).
  - Delete [crates/mo-check/src/apis.rs](../../crates/mo-check/src/apis.rs) (3,526 LOC) and all `ApiTest` / `ApiTest.App` checks in `crates/mo-check/src/infer/calls.rs`.
  - Delete [crates/mo-lower/src/apis.rs](../../crates/mo-lower/src/apis.rs) (3,280 LOC) and `ApiTest` lowering.
  - Retire `E0108` (`API_BLOCK`), `E0109` (`API_ROUTE`), `E0110` (`API_STATUS`) from [crates/mo-def/defs/codes.h](../../crates/mo-def/defs/codes.h) and their `tests/errors/` & `tests/check/diagnostics/` fixtures.
- **Runtime, Hostops & Stdlib:**
  - Delete [lib/api.mo](../../lib/api.mo) (1,926 LOC).
  - Delete `NETWORK_AUTHORIZE_RELAY_RAW` from [crates/mo-def/defs/hostops.def](../../crates/mo-def/defs/hostops.def) and its `crates/mo-host` implementation.
  - Delete all 45+ legacy `MO_LIMIT_API_*` constants from [crates/mo-def/defs/limits.h](../../crates/mo-def/defs/limits.h).
  - Delete [crates/mo-service/src/api_server.rs](../../crates/mo-service/src/api_server.rs) (4,983 LOC), [api_admin.rs](../../crates/mo-service/src/api_admin.rs) (951 LOC), [ws_hub.rs](../../crates/mo-service/src/ws_hub.rs) (1,004 LOC), [sse_broker.rs](../../crates/mo-service/src/sse_broker.rs) (1,015 LOC), [sse_relay.rs](../../crates/mo-service/src/sse_relay.rs) (1,524 LOC), [websocket.rs](../../crates/mo-service/src/websocket.rs) (63 LOC), and [client_stream.rs](../../crates/mo-service/src/client_stream.rs) (279 LOC).
- **CLI & `mo-service` Scoping:**
  - `crates/mo-service` retains **strictly** durable-actor persistence (`store/`, `store_path.rs`), durable actor runtime bridging (`durable_actors.rs`), `mo serve` durable host (`serve.rs`, `service_loop/`, `listener/`), `--admin-socket` + `mo push` live upgrades (`upgrade/`, `protocol/`), and `fetch.rs` / `history.rs`.
  - When a `durable actor` program also defines `main`, `mo serve --data DIR` boots the durable actor store, injects live durable actor handles + `HttpServer` into `main`, and gracefully drains/restarts `main` on `mo push`.
  - Move `--watch` to `mo run --watch` (~80 LOC file-watcher restart loop in `crates/mo-cli`).
  - Delete `--inspector` (`/__mo`) and the old `api_server`-coupled `--record` flag cleanly.
- **One-Wave Migrations (Same Commit Wave, Zero Shims):**
  - `packages/arvo/` (all 12 modules + `WebTest` updated from `Api` to `HttpServer` / `Web`).
  - `examples/arvo-starter/` (`main.mo`, `routes.mo` + end-to-end zero-socket tests).
  - All 6 services under `services/`:
    - [services/task-queue/main.mo](../../services/task-queue/main.mo) (`durable actor TaskQueue` + `main` serving `Mcp.http_handler` with `require_bearer` via `mo serve --data DIR`).
    - `services/mo-gateway/main.mo`, `services/mo-pipe/main.mo`, `services/mo-pocket/main.mo` (SSE via `Web.PubSub`), `services/mo-pulse/main.mo`, `services/mo-vcr/main.mo`.
  - Update [docs/reference/README.md](../reference/README.md), [docs/agent-guide.md](../agent-guide.md), [docs/design/library.md](../design/library.md), [docs/design/sandbox-properties.md](../design/sandbox-properties.md), `tests/conformance/reference.tsv`, and `ci/cli_*.py` / `tests/cli/`.

---

## 5. Tradeoffs & Alternatives Considered

| Choice | Chosen Approach | Alternative Considered | Why Chosen Wins |
| --- | --- | --- | --- |
| Transport level | Structured `HttpServer` capability (`rustls`, HTTP/1.1, WS, SSE) + `listener.serve(processes, handler)` | Raw TCP socket capability + pure-Mo HTTP/1.1 parser | Keeps request-smuggling security & fast framing in Rust, preserves Phase 2 single-owner handle confinement without a borrow checker, and enables zero-socket `HttpServer.fake()`. |
| Durable actor + HTTP | `mo serve --data DIR` runs durable actors + optional `main(..., http: HttpServer)` in one OS process | Separate OS processes for durable actor vs HTTP server | Preserves single-binary living-software ergonomics for `task-queue` by reusing existing `durable_actors.rs` `ActorBackend` bridge. |
| Stdlib vs Arvo split | Thin `lib/http-server.mo` + pure-Mo `lib/web.mo` + `lib/mcp.mo`; full-stack `packages/arvo/` on top | Router only in `packages/arvo/` OR everything merged into `lib/http-server.mo` | Prevents every lightweight service from pulling in Inertia/Session, while keeping the trusted hostop boundary strictly isolated from routing code. |
| OpenAPI & MCP input schemas | Fix `Json.schema[T]()` + explicit input structs | Compiler function-parameter reflection | Zero compiler magic, decouples internal parameter names from wire contracts, matches FastAPI/Axum/Go idioms. |
| `--watch`, `--inspector`, `--record` | Move `--watch` to `mo run --watch`; delete `--inspector` & old `api_server` `--record` | Port old `.motrace` recorder onto `HttpServer` now | Keeps dev reload without coupling `HttpServer` to a trace format Phase 5 VOPR will replace. |

---

## 6. Verification & Exit Gates

Every milestone must prove itself with concrete, reproducible evidence (with `>= 85%` coverage on new/changed Rust and Mo modules, zero code comments, and zero `unsafe` / OpenSSL / `libsqlite3`):

- **Milestone `3.1` Exit Gate:**
  - Unit & integration tests for `HttpServer`: `allow_bind` confinement (positive & negative space), HTTP/1.1 keep-alive, chunked streaming request/response bodies, `rustls` loopback TLS from PEM bytes, RFC 6455 WebSocket echo/close/limits, SSE framing & injection escaping, all `MO_LIMIT_HTTP_SERVER_*` boundary rejections, and zero-socket `HttpServer.fake()`.
  - Compile-time negative tests in `tests/check/diagnostics/` verifying `HttpExchange`/`HttpWebSocket`/`HttpSseStream` cannot cross `processes.spawn` or enter `Pid(T)`.
  - `sh ci/library_map.sh` and `bash ci/check.sh rust drivers` pass.
- **Milestone `3.2` Exit Gate:**
  - `Json.schema[T]()` recursive `"$defs"` tests + schema-vs-encoder conformance tests across every `Json`-capable Mo type.
  - Pure-Mo demo & test suite proving HTTP routes, scoped middleware, CORS, confined `ReadFiles` static ETag/304, exhaustive `case` error mapping, OpenAPI 3.1 `/openapi.json` + `/docs`, `Web.PubSub` WebSocket & SSE fan-out, supervised `Arvo.Jobs` workers, and `lib/mcp.mo` JSON-RPC 2.0 — verified via **both** zero-socket `mo test` and live loopback tests.
- **Milestone `3.3` Exit Gate:**
  - `crates/mo-check/src/apis.rs`, `crates/mo-lower/src/apis.rs`, `lib/api.mo`, `api_server.rs`, `api_admin.rs`, `ws_hub.rs`, `sse_broker.rs`, `sse_relay.rs`, and `NETWORK_AUTHORIZE_RELAY_RAW` are completely absent (verified by `git grep`).
  - `make -C grammar grammar` passes with zero conflicts and `api` usable as an ordinary identifier.
  - `mo test` passes on `packages/arvo/`, `examples/arvo-starter/`, `services/task-queue/queue-tests.mo`, and all 5 other `services/*`.
  - Live `mo serve --data DIR` + `mo push` upgrade test passes on `services/task-queue/main.mo` preserving SQLite state while draining/restarting HTTP `/mcp`.
  - `sh ci/library_map.sh`, `python3 ci/check_conformance.py`, `mo run tools/linkcheck.mo`, and `bash ci/check.sh rust drivers static` pass with zero failures.
