# Design Memo: Phase 3 — Thin `HttpServer` Brick & Pure-Mo Web / Arvo (Milestones `3.1`–`3.3`)

**Status:** APPROVED by Robert (Governance Gate passed, including pre-implementation amendments ratified on 2026-12-05).
**Authority:** Implements Decision 3 of [CONSTITUTION.md](../CONSTITUTION.md) and Phase 3 (`3.1`–`3.3`) of [ROADMAP.md](../ROADMAP.md).

---

## 1. Problem It Solves

Today Mo's web story is split across ~18,200 lines of compiler-hardcoded DSL machinery and hardcoded Rust server sprawl:
- `api ... end` compiler syntax, typechecking, lowering, and `ApiTest` magic ([crates/mo-check/src/apis.rs](../../crates/mo-check/src/apis.rs), [crates/mo-lower/src/apis.rs](../../crates/mo-lower/src/apis.rs), [grammar/mo.y](../../grammar/mo.y)).
- Hardcoded Rust HTTP, telemetry dashboard, WebSocket hub, SSE broker, outbound SSE relay, and job queue code in [crates/mo-service/src/](../../crates/mo-service/src/lib.rs) (`api_server.rs`, `api_admin.rs`, `ws_hub.rs`, `sse_broker.rs`, `sse_relay.rs`, `websocket.rs`, `client_stream.rs`) plus relay helpers in `crates/mo-host/src/{relay,relay_json}.rs`.
- Effect-smuggling response wrappers in [lib/api.mo](../../lib/api.mo) (`Effect` carrying `WebSocketUpgrade`, `SseSubscribe`, `SsePublishEffect`, `SseRelayEffect`, `SpawnJob`).
- A recursive `$ref` bug in existing `Json.schema[T]()` ([crates/mo-lower/src/abilities.rs](../../crates/mo-lower/src/abilities.rs)), which emits `"$ref": "#/$defs/<Name>"` without ever emitting `"$defs"`.

Phase 3 replaces all ~18,200 LOC of compiler/Rust web sprawl with **one thin, capability-confined `HttpServer` transport brick** plus **100% pure-Mo web libraries** (`lib/web.mo`, `lib/mcp.mo`, and migrated `packages/arvo/`) running on top of Phase 2 BEAM processes.

---

## 2. Locked Design Choices (Ratified)

1. **Thin `HttpServer` transport capability & clean `mo run` / `mo serve` split:**
   - Root capability `HttpServer` (the single new global built-in type) granted to `main`, narrowable via `http.allow_bind(host, port)`. TLS takes PEM bytes (`Option(TlsConfig)`) read via `ReadFiles` (never bypassing `Files` confinement).
   - Six nested single-owner sub-handles matching Mo's `Files.File` / `Sqlite.Database` / `Command.Process` convention: `HttpServer.Listener`, `HttpServer.Exchange`, `HttpServer.BodyReader`, `HttpServer.BodyWriter`, `HttpServer.SseStream`, `HttpServer.WebSocket` (all automatically gated by the `HttpServer` package ceiling).
   - Single-step deadline-bounded `listener.accept_spawn(processes, timeout, fn(exchange) ... end)` accepts one connection and atomically constructs the exclusive `HttpServer.Exchange` directly on a freshly spawned Phase 2 child process's isolated heap — preserving single-owner confinement while letting pure-Mo server loops (`HttpServer.serve` / `HttpServer.start`) handle graceful `Shutdown` via `Mailbox`, `Supervisor`, loopback tests, and `mo push` drains.
   - `HttpServer.fake()` runs the identical `Listener`/`Exchange`/`BodyReader`/`BodyWriter`/`SseStream`/`WebSocket` state machine over in-memory bounded channels with zero OS sockets (compatible with Phase 2 VOPR `mo test --sim`), while pure HTTP route/middleware/OpenAPI/MCP tests call `router.handle(req)` directly in pure Mo with zero hostops.
   - Standalone web apps run under **`mo run`** (with `mo run --watch` for local reload). Durable-actor services run under **`mo serve --data DIR`** (which also runs `main` alongside durable actors for hybrid services like `services/task-queue`, draining/restarting `main` on `mo push`).
2. **Two tight stdlib modules (`lib/http-server.mo` + `lib/web.mo`) + full-stack `packages/arvo/` on top:**
   - `lib/http-server.mo`: minimal transport bindings, `Request`/`Response` (zero `effects` smuggling), streaming bodies, SSE writer, RFC 6455 `WebSocket`, pure-Mo `serve`/`start`/`fake_send`, and `HttpServer.fake()`.
   - `lib/web.mo`: 100% pure-Mo composable `Web.Router`, `scope`, plain-function middleware, CORS, `ReadFiles`-confined static asset server (ETag/304/immutable cache headers), exhaustive `case` error-to-status helpers, `Web.PubSub(Msg)`, and OpenAPI 3.1 generation.
   - `packages/arvo/`: keeps its 12 full-stack modules (`Inertia`, `Session`, `Cookie`, `Csrf`, `Flash`, `Form`, `Changeset`, `Auth`, `Audit`, `Migrations`, `Jobs`, `WebTest`), migrating imports from `Api` to `HttpServer` + `Web`.
3. **Fix `Json.schema[T]()` + FastAPI-style OpenAPI 3.1 + pure-Mo `lib/mcp.mo` (explicit input structs, zero reflection magic):**
   - Fix `derive_json_schema` in `mo-lower` to emit valid JSON Schema 2020-12 / OpenAPI 3.1 `"$defs"` on recursive/nested types (disambiguating colliding short names across modules).
   - Typed routes (`post_json[In, Out, Err]`, etc.) in `lib/web.mo` auto-capture `Json.schema[In]()` / `Json.schema[Out]()`, decode strictly, map errors exhaustively, and serve `GET /openapi.json` + `GET /docs`.
   - `lib/mcp.mo` implements MCP-over-HTTP JSON-RPC 2.0 (`initialize`, `ping`, `tools/list`, `tools/call`) in ~250 LOC of pure Mo using explicit input structs.
4. **Process-backed hubs/jobs & one-wave hard deletion (zero shims):**
   - `Web.PubSub(Msg)` (supervised Phase 2 process + `Process.monitor` pruning) replaces `ws_hub.rs` and `sse_broker.rs`.
   - Pure-Mo `Http.open_stream` -> `HttpServer.SseStream` replaces `sse_relay.rs`, deleting `NETWORK_AUTHORIZE_RELAY_RAW` and `crates/mo-host/src/{relay,relay_json}.rs`.
   - Supervised Phase 2 workers + `Arvo.Jobs` replace `api` `job` syntax and `SpawnJob`.
   - Delete `api` keyword/grammar, `apis.rs`, `ApiTest`, `lib/api.mo`, `api_server.rs`, `api_admin.rs` (`--inspector`), old `api_server` `--record` glue, and migrate `packages/arvo/`, `examples/arvo-starter/`, and all 6 `services/*` in one wave.

---

## 3. Architecture Overview

```mermaid
flowchart LR
    Client["HTTP / TLS / WS / SSE Client"] --> Brick["crates/mo-host HttpServer Brick (rustls, HTTP/1.1, WS RFC 6455, SSE framing)"]
    Brick -->|"listener.accept_spawn(processes, timeout, handler)"| Proc["Phase 2 Process per Connection (Isolated Heap + Exclusive Exchange)"]
    Proc --> Router["lib/web.mo (Pure-Mo Router, Middleware, Static ReadFiles, OpenAPI 3.1)"]
    Router --> Arvo["packages/arvo (Inertia, Session, Csrf, Form, Jobs)"]
    Router --> Mcp["lib/mcp.mo (JSON-RPC 2.0 MCP over Json.schema[T]())"]
    Proc <-->|"Pid / monitor"| PubSub["Web.PubSub(Msg) Process (WS Rooms & SSE Fan-out)"]
    Mcp --> Durable["durable actor via mo-service ActorBackend (optional under mo serve)"]
    Fake["HttpServer.fake() (Zero Sockets)"] -->|"Same Listener / Exchange / BodyReader / WS"| Proc
```

### Target `.mo` Ergonomics

Note: per-connection handlers capture only spawn-safe capabilities (`Sqlite`, `ReadFiles`, `Clock`, `Env`, `Pid`, `durable actor` handles) — never a single-owner `Sqlite.Database`.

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

fn build_router(sqlite: Sqlite, files: ReadFiles, clock: Clock, env: Env, hub: Pid(HubMsg)) : Web.Router
  Web.router()
    .static_dir("/assets", files.within("public/assets"))
    .get("/login", fn(req) Web.to_response(Routes.show_login(req, sqlite, files, clock, env), app_error) end)
    .scope("/bills", fn(r)
      r.wrap(require_member(sqlite, clock, env))
       .post_json[PayInput, Routes.Bill, Routes.AppError](
         "/:id/pay",
         summary: "Mark a bill in-flight",
         on_error: app_error,
         handler: fn(req, input) Routes.pay_bill(req, input, sqlite, clock) end
       )
    end)
    .sse("/events", fn(req, sse) stream_hub_events(req, sse, hub) end)
    .mount_openapi(title: "Household Bills", version: "1.0.0")
end

fn main(http: HttpServer, processes: Processes, sqlite: Sqlite, files: ReadFiles, clock: Clock, env: Env) : Unit
  hub = Web.start_pubsub(processes) or stop "pubsub failed"
  router = build_router(sqlite, files, clock, env, hub)
  listener = http.listen(HttpServer.config("127.0.0.1", 8080)) or stop "listen failed"
  _ = HttpServer.serve(listener, processes, router.exchange_handler)
end
```

---

## 4. Detailed Plan by Milestone (3 Ordered Verified Slices)

### Milestone `3.1` — Thin Capability-Confined `HttpServer` Transport Brick `[GATE]`

#### Surface Types & Capability Tags (`core.h`, `mo-bytecode`, `formal/MoCore/Syntax.lean`, `mo-check`)
- **Capability discriminants (`23..=29`, zero new keywords, zero `*_raw` hostops):**
  - `23`: `HttpServer` (root capability, arity 0 — granted to `main`, shareable across `processes.spawn`, narrowable via `allow_bind`, fakeable via `HttpServer.fake()`).
  - `24`: `HttpServer.Listener` (single-owner listener handle bound to a host/port/TLS config).
  - `25`: `HttpServer.Exchange` (single-owner handle for one HTTP/1.1 connection/exchange).
  - `26`: `HttpServer.BodyReader` (single-owner streaming request/response body reader).
  - `27`: `HttpServer.BodyWriter` (single-owner streaming chunked HTTP response writer).
  - `28`: `HttpServer.SseStream` (single-owner typed SSE event writer).
  - `29`: `HttpServer.WebSocket` (single-owner RFC 6455 WebSocket reusing `mo_host::websocket` framing).
- **Confinement & capability rules (`crates/mo-check/src/{types,captures,ceilings}.rs`):**
  - `HttpServer` is shareable across `processes.spawn` and `listener.accept_spawn`.
  - All 6 `HttpServer.*` sub-handles are single-owner handles forbidden across `spawn`, `accept_spawn`, and inside `Pid(T)` messages (`E0091`).
  - `HttpServer.accept_spawn` enforces the exact same spawn-capture confinement rule on its `handler` closure as `Processes.spawn`.
  - Package ceiling `"HttpServer"` automatically covers all 7 types (`capability_allowed` splits on `.`); `allow = []` packages cannot listen or touch server handles.

#### `lib/http-server.mo` Pure-Mo Data & Collision-Free Error Types
- `struct Config(host: Text, port: Int, tls: Option(TlsConfig), max_body_bytes: Int, idle_timeout: Duration)`
- `struct TlsConfig(cert_pem: Bytes, key_pem: Bytes)`
- `struct Request(method: Text, path: Text, query: List((Text, Text)), headers: List((Text, Text)), body: Bytes, params: Map(Text, Text), remote_addr: Text)`
- `struct Response(status: Int, headers: List((Text, Text)), body: Bytes)`
- `struct SseEvent(event: Option(Text), id: Option(Text), data: Text)`
- `enum ServerCmd`: `Shutdown(reply: Pid(Unit))`
- `enum ServerError`: `BindDenied(host: Text, port: Int) | AddressInUse(host: Text, port: Int) | InvalidTls(reason: Text) | TooManyConnections | BodyTooLarge(limit: Int) | TimedOut | ProtocolError(reason: Text) | AlreadyResponded | ConnectionClosed | IoError(reason: Text)`
- `enum WsMessage`: `WsText(Text) | WsBytes(Bytes) | WsClosed(code: Int, reason: Text)`
- Pure-Mo helpers: `config`, `serve`, `start` (supervised server loop returning `(Pid(ServerCmd), Int)` bound port), `fake_send` (reads `fake_open`'s `BodyReader` to EOF into `Response`), `text`, `json_status`, `redirect`, header/cookie helpers.

#### Locked Hostop Contract (`crates/mo-def/defs/hostops.def`, Wire IDs `147..=171`)

All 25 hostops belong to module `"HttpServer"`, return typed `Result` enums (zero `*_raw`), and use distinct receiver types for overloaded method names (`close`, `ping`):

| Wire | ID | Method | Signature | Params | Spec-only |
| --- | --- | --- | --- | --- | --- |
| `147` | `HTTP_SERVER_ALLOW_BIND` | `allow_bind` | `fn(HttpServer, Text, Int) : HttpServer` | `"bbb"` | `false` |
| `148` | `HTTP_SERVER_LISTEN` | `listen` | `fn(HttpServer, HttpServer.Config) : Result(HttpServer.Listener, HttpServer.ServerError)` | `"bb"` | `false` |
| `149` | `HTTP_SERVER_FAKE` | `fake` | `fn() : HttpServer` | `""` | `true` |
| `150` | `HTTP_SERVER_FAKE_OPEN` | `fake_open` | `fn(HttpServer, Int, HttpServer.Request, Duration) : Result((Int, List((Text, Text)), HttpServer.BodyReader), HttpServer.ServerError)` | `"bbbb"` | `true` |
| `151` | `HTTP_SERVER_FAKE_WS` | `fake_ws` | `fn(HttpServer, Int, HttpServer.Request, Duration) : Result(HttpServer.WebSocket, HttpServer.ServerError)` | `"bbbb"` | `true` |
| `152` | `HTTP_LISTENER_PORT` | `port` | `fn(HttpServer.Listener) : Int` | `"b"` | `false` |
| `153` | `HTTP_LISTENER_ACCEPT_SPAWN` | `accept_spawn` | `fn(HttpServer.Listener, Processes, Duration, fn(HttpServer.Exchange) : Unit) : Result(ProcessId, HttpServer.ServerError)` | `"bbbb"` | `false` |
| `154` | `HTTP_LISTENER_CLOSE` | `close` | `fn(HttpServer.Listener)` | `"b"` | `false` |
| `155` | `HTTP_EXCHANGE_REQUEST` | `request` | `fn(HttpServer.Exchange) : Result(HttpServer.Request, HttpServer.ServerError)` | `"b"` | `false` |
| `156` | `HTTP_EXCHANGE_BODY_READER` | `body_reader` | `fn(HttpServer.Exchange) : Result(HttpServer.BodyReader, HttpServer.ServerError)` | `"b"` | `false` |
| `157` | `HTTP_EXCHANGE_RESPOND` | `respond` | `fn(HttpServer.Exchange, HttpServer.Response) : Result(Unit, HttpServer.ServerError)` | `"bb"` | `false` |
| `158` | `HTTP_EXCHANGE_START_STREAM` | `start_stream` | `fn(HttpServer.Exchange, Int, List((Text, Text))) : Result(HttpServer.BodyWriter, HttpServer.ServerError)` | `"bbb"` | `false` |
| `159` | `HTTP_EXCHANGE_START_SSE` | `start_sse` | `fn(HttpServer.Exchange, List((Text, Text))) : Result(HttpServer.SseStream, HttpServer.ServerError)` | `"bb"` | `false` |
| `160` | `HTTP_EXCHANGE_UPGRADE_WS` | `upgrade_ws` | `fn(HttpServer.Exchange) : Result(HttpServer.WebSocket, HttpServer.ServerError)` | `"b"` | `false` |
| `161` | `HTTP_BODY_READER_NEXT` | `next_chunk` | `fn(HttpServer.BodyReader, Int, Duration) : Result(Option(Bytes), HttpServer.ServerError)` | `"bbb"` | `false` |
| `162` | `HTTP_BODY_WRITER_WRITE` | `write_chunk` | `fn(HttpServer.BodyWriter, Bytes) : Result(Unit, HttpServer.ServerError)` | `"bb"` | `false` |
| `163` | `HTTP_BODY_WRITER_FINISH` | `finish` | `fn(HttpServer.BodyWriter) : Result(Unit, HttpServer.ServerError)` | `"b"` | `false` |
| `164` | `HTTP_SSE_SEND` | `send` | `fn(HttpServer.SseStream, HttpServer.SseEvent) : Result(Unit, HttpServer.ServerError)` | `"bb"` | `false` |
| `165` | `HTTP_SSE_PING` | `ping` | `fn(HttpServer.SseStream) : Result(Unit, HttpServer.ServerError)` | `"b"` | `false` |
| `166` | `HTTP_SSE_CLOSE` | `close` | `fn(HttpServer.SseStream)` | `"b"` | `false` |
| `167` | `HTTP_WS_RECEIVE` | `receive` | `fn(HttpServer.WebSocket, Duration) : Result(HttpServer.WsMessage, HttpServer.ServerError)` | `"bb"` | `false` |
| `168` | `HTTP_WS_SEND_TEXT` | `send_text` | `fn(HttpServer.WebSocket, Text) : Result(Unit, HttpServer.ServerError)` | `"bb"` | `false` |
| `169` | `HTTP_WS_SEND_BYTES` | `send_bytes` | `fn(HttpServer.WebSocket, Bytes) : Result(Unit, HttpServer.ServerError)` | `"bb"` | `false` |
| `170` | `HTTP_WS_PING` | `ping` | `fn(HttpServer.WebSocket, Bytes) : Result(Unit, HttpServer.ServerError)` | `"bb"` | `false` |
| `171` | `HTTP_WS_CLOSE` | `close` | `fn(HttpServer.WebSocket, Int, Text) : Result(Unit, HttpServer.ServerError)` | `"bbb"` | `false` |

#### Named Transport Limits (`crates/mo-def/defs/limits.h`)
- `MO_LIMIT_HTTP_SERVER_LISTENERS = 16`
- `MO_LIMIT_HTTP_SERVER_CONNECTIONS = 1024`
- `MO_LIMIT_HTTP_SERVER_HEADER_BYTES = 32768`
- `MO_LIMIT_HTTP_SERVER_HEADERS = 128`
- `MO_LIMIT_HTTP_SERVER_BODY_BYTES = (16 * 1024 * 1024)`
- `MO_LIMIT_HTTP_SERVER_KEEPALIVE_REQUESTS = 100`
- `MO_LIMIT_HTTP_SERVER_HEADER_TIMEOUT_MS = 15000`
- `MO_LIMIT_HTTP_SERVER_IDLE_TIMEOUT_MS = 30000`
- `MO_LIMIT_HTTP_SERVER_TLS_HANDSHAKE_MS = 10000`
- `MO_LIMIT_HTTP_SERVER_WS_MESSAGE_BYTES = (1 << 20)` (also migrate [crates/mo-host/src/websocket.rs](../../crates/mo-host/src/websocket.rs) from `MO_LIMIT_API_WS_MESSAGE_BYTES` to this limit in `3.1`)

#### Rust Runtime (`crates/mo-host/src/http_server.rs` + `crates/mo-vm/src/scheduler.rs`)
- HTTP/1.1 keep-alive & chunked transfer encoding, `rustls` TLS from PEM bytes, streaming request/response chunks, RFC 6455 upgrade & framing via existing `mo_host::websocket`, SSE wire formatting with CR/LF injection protection.
- Blocking socket operations run on Phase 2's bounded `IoPool` so parked connections never stall sibling Mo processes.
- `HTTP_LISTENER_ACCEPT_SPAWN` suspends in `crates/mo-vm/src/scheduler.rs` (via `IoPool` in real mode, or in-memory listener queue in `HttpServer.fake()` mode), then reuses `op_spawn` (`WorkerClosureSeed` + `ChildBudget`) to create the child process with its exclusive `HttpServer.Exchange`.
- `HttpServer.fake()` uses in-memory bounded channels driven cooperatively by the Phase 2 `Scheduler` (zero OS sockets, zero OS threads, 100% deterministic under `mo test --sim`).

---

### Milestone `3.2` — `Json.schema[T]()` Fix & Pure-Mo Web / OpenAPI / PubSub / Jobs / MCP Core `[GATE]`

1. **Fix & verify `Json.schema[T]()` ([crates/mo-lower/src/abilities.rs](../../crates/mo-lower/src/abilities.rs), [lib/json.mo](../../lib/json.mo)):**
   - Fix recursive & nested data types so any `"$ref": "#/$defs/<Name>"` emits a complete top-level `"$defs"` object mapping each referenced type key to its schema (valid Draft 2020-12 & OpenAPI 3.1.0, disambiguating colliding short names across modules).
   - Add round-trip conformance tests proving every `Json`-capable Mo type's `Json.encode(v)` validates against `Json.schema[T]()`.
2. **Pure-Mo Web Core (`lib/web.mo`, zero hostops):**
   - Composable `Web.Router`: `get`, `post`, `put`, `patch`, `delete`, `scope`, `:param` / `*tail` path params, typed path/query parsers, automatic `404` & `405` + `Allow`, `ws` and `sse` streaming route mounts, plus pure `router.handle(req)` for zero-hostop unit tests.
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
  - Delete `NETWORK_AUTHORIZE_RELAY_RAW` from [crates/mo-def/defs/hostops.def](../../crates/mo-def/defs/hostops.def), `crates/mo-def/defs/ops.def`, `crates/mo-lower/`, and `crates/mo-host/`.
  - Delete `crates/mo-host/src/relay.rs` and `crates/mo-host/src/relay_json.rs` (used solely by `sse_relay.rs` and `sse_broker.rs`).
  - Delete all legacy `MO_LIMIT_API_*` constants from [crates/mo-def/defs/limits.h](../../crates/mo-def/defs/limits.h).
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
| Connection handoff | Single-step `HttpServer.accept_spawn(listener, processes, timeout, handler)` | Blocking-forever `HTTP_LISTENER_SERVE` OR raw `accept()` returning `Exchange` | Preserves single-owner `Exchange` confinement without linear types, lets pure-Mo loops handle `Shutdown`/`Supervisor`/`mo push` drain cleanly, and reuses `op_spawn` directly. |
| Handle naming | Single global `HttpServer` + 6 nested `HttpServer.*` types | 7 top-level built-in `Http*` types | Matches `Files.File` / `Sqlite.Database` / `Command.Process`, automatically inherits package ceiling, and avoids polluting global type names. |
| Fake transport | 3 spec-only ops (`fake`, `fake_open`, `fake_ws`) reusing `BodyReader` & `WebSocket` | `HTTP_SERVER_FAKE_DISPATCH` invoking closures from `mo-host` | Zero VM-callback hacks, zero new fake client types, 100% compatible with Phase 2 VOPR (`mo test --sim`), while pure route tests skip hostops entirely via `router.handle(req)`. |
| Durable actor + HTTP | `mo serve --data DIR` runs durable actors + optional `main(..., http: HttpServer)` in one OS process | Separate OS processes for durable actor vs HTTP server | Preserves single-binary living-software ergonomics for `task-queue` by reusing existing `durable_actors.rs` `ActorBackend` bridge. |
| OpenAPI & MCP input schemas | Fix `Json.schema[T]()` + explicit input structs | Compiler function-parameter reflection | Zero compiler magic, decouples internal parameter names from wire contracts, matches FastAPI/Axum/Go idioms. |

---

## 6. Verification & Exit Gates

Every milestone must prove itself with concrete, reproducible evidence (`>= 85%` coverage on new/changed Rust and Mo modules, zero code comments, zero `unsafe` / OpenSSL / `libsqlite3`):

- **Milestone `3.1` Exit Gate:**
  - Unit & integration tests for `HttpServer`: `allow_bind` confinement (positive & negative space), HTTP/1.1 keep-alive, chunked streaming request/response bodies, `rustls` loopback TLS from PEM bytes, RFC 6455 WebSocket echo/close/limits, SSE framing & injection escaping, all `MO_LIMIT_HTTP_SERVER_*` boundary rejections, graceful shutdown via `HttpServer.start`, and zero-socket `HttpServer.fake()` under both `mo test` and `mo test --sim`.
  - Compile-time negative tests in `tests/check/diagnostics/` verifying all 6 `HttpServer.*` handles cannot cross `spawn`/`accept_spawn` or enter `Pid(T)`, and `allow = []` packages cannot use `HttpServer`.
  - `sh ci/library_map.sh` and `CI=1 bash ci/check.sh rust drivers static lean` pass.
- **Milestone `3.2` Exit Gate:**
  - `Json.schema[T]()` recursive `"$defs"` + cross-module collision tests + schema-vs-encoder conformance tests across every `Json`-capable Mo type.
  - Pure-Mo demo & test suite proving HTTP routes, scoped middleware, CORS, confined `ReadFiles` static ETag/304, exhaustive `case` error mapping, OpenAPI 3.1 `/openapi.json` + `/docs`, `Web.PubSub` WebSocket & SSE fan-out, supervised `Arvo.Jobs` workers, and `lib/mcp.mo` JSON-RPC 2.0 — verified via **both** zero-socket `mo test` / `mo test --sim` and live loopback tests.
- **Milestone `3.3` Exit Gate:**
  - `crates/mo-check/src/apis.rs`, `crates/mo-lower/src/apis.rs`, `lib/api.mo`, `api_server.rs`, `api_admin.rs`, `ws_hub.rs`, `sse_broker.rs`, `sse_relay.rs`, `crates/mo-host/src/{relay,relay_json}.rs`, and `NETWORK_AUTHORIZE_RELAY_RAW` are completely absent (verified by `git grep`).
  - `make -C grammar grammar` passes with zero conflicts and `api` usable as an ordinary identifier.
  - `mo test` passes on `packages/arvo/`, `examples/arvo-starter/`, `services/task-queue/queue-tests.mo`, and all 5 other `services/*`.
  - Live `mo serve --data DIR` + `mo push` upgrade test passes on `services/task-queue/main.mo` preserving SQLite state while draining/restarting HTTP `/mcp`.
  - `sh ci/library_map.sh`, `python3 ci/check_conformance.py`, `mo run tools/linkcheck.mo`, and `CI=1 bash ci/check.sh rust drivers static lean models` pass with zero failures.
