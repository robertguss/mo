# Mo Services

Six real-world services and servers written in Mo, demonstrating Mo's pure-Mo `Web.Router` + `HttpServer` HTTP servers, composable in-process BEAM-style `actor`s, `durable actor` persistence, SQLite storage, HTTPS capabilities, and `Mcp.server` endpoints.

## Services

| Service | Entry | Kind | What it demonstrates |
| --- | --- | --- | --- |
| [`mo-gateway`](mo-gateway/main.mo) | `services/mo-gateway/main.mo` | `Web` + `actor` | Local/team LLM proxy, prompt cache, SSE streaming, and exact sub-cent 128-bit `Decimal` token budgeting via an in-process `Budget` actor and SQLite telemetry. |
| [`mo-pocket`](mo-pocket/main.mo) | `services/mo-pocket/main.mo` | `Web` + `actor` | Typed single-binary backend-in-a-box: SQLite user authentication, collection CRUD with ownership rules, automatic OpenAPI 3.1, and a `RealtimeHub` SSE actor. |
| [`mo-pulse`](mo-pulse/main.mo) | `services/mo-pulse/main.mo` | `Web` + 3 `actor`s | Self-hosted error tracker, batched structured log sink with SQLite inverted full-text search, and HTTPS uptime monitor composing `AlertDedup`, `BatchWriter`, and `UptimePinger` actors. |
| [`mo-pipe`](mo-pipe/main.mo) | `services/mo-pipe/main.mo` | `Web` + `actor` | Single-binary scheduled API sync and ETL daemon with a `PipeScheduler` actor, SQLite watermark cursor tracking, schema-drift alerts, and a status API. |
| [`mo-vcr`](mo-vcr/main.mo) | `services/mo-vcr/main.mo` | `Web` + `actor` | Recording HTTPS proxy, deterministic cassette replay server, chaos-injection actor, and SQLite payload drift inspector. |
| [`task-queue`](task-queue/main.mo) | `services/task-queue/main.mo` | `Web` + `Mcp` + `durable actor` | Durable MCP task queue with lease expiry, retry limits, SQLite snapshot + recovery-log persistence, crash supervision, live operator views, and typed live upgrades. |

## Testing and running

Every service passes `mo test` with zero external sockets or disk side effects (using `Web.handle`, `Mcp.handle_json`, `Actor.start`, `Actor.start_at`, `Sqlite.in_memory()`, and `Network.fake(...)`):

```sh
mo test services/mo-gateway/main.mo
mo test services/mo-pocket/main.mo
mo test services/mo-pulse/main.mo
mo test services/mo-pipe/main.mo
mo test services/mo-vcr/main.mo
mo test services/task-queue/queue-tests.mo
mo test services/task-queue/main.mo
```

Start an HTTP service locally with `mo run`:

```sh
mkdir -p /tmp/mo-pocket-data
MO_PORT=8080 mo run services/mo-pocket/main.mo --allow-bind 127.0.0.1:8080 --sqlite /tmp/mo-pocket-data
```

The task queue pairs a `durable actor` with a `fn main` HTTP server that exposes MCP at `/mcp` via `Mcp.server`.
Set `QUEUE_TOKEN` before starting it. MCP requests use that value in the
`Authorization: Bearer …` header. The optional Unix admin socket exposes local
operator commands (`mo push`, `mo query`, `mo history`, `mo diff`) through filesystem permissions.

Keep the original SQLite data directory and export its state with the Mo version
that recorded it before migrating from the old `service` syntax. A new data directory
starts an empty queue.

```sh
mkdir -p /tmp/task-queue-data
export QUEUE_TOKEN="replace-with-your-token"
mo serve services/task-queue/main.mo \
  --port 8000 \
  --data /tmp/task-queue-data \
  --admin-socket /tmp/task-queue-admin.sock
```

List the queue tools from another shell with the same `QUEUE_TOKEN` value.

```sh
curl http://127.0.0.1:8000/mcp \
  -H "Authorization: Bearer $QUEUE_TOKEN" \
  -H 'Content-Type: application/json' \
  -H 'Accept: application/json, text/event-stream' \
  -H 'MCP-Protocol-Version: 2025-06-18' \
  --data '{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}'
```
