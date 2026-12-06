module Main
use Crypto
use HttpServer
use Json
use Mcp
use Web

struct ServiceState
  items: List(Text)
end

durable actor ServiceStore
  state ServiceState = ServiceState(items: [])
  calls add_item, list_items
end

fn add_item(state: ServiceState, _now: Time, item: Text) : (ServiceState, Int)
  next = state.items.append(item)
  (ServiceState(items: next), next.size)
end

fn list_items(state: ServiceState, _now: Time) : List(Text)
  state.items
end

struct AddArgs
  item: Text
end

struct AddOut
  count: Int
end

struct ListOut
  items: List(Text)
end

struct AppCtx
  store: ServiceStore
  bearer_token: Text
end

fn bearer_authorized?(req: HttpServer.Request, expected: Text) : Bool
  return false if expected.empty?
  case req.header("authorization")
    None: false
    Some(value):
      case value.drop_prefix("Bearer ")
        None: false
        Some(got): Crypto.constant_time_eq?(got.trim.bytes, expected.bytes)
      end
  end
end

fn build_mcp() : Mcp.Server(AppCtx)
  Mcp.server[AppCtx]("mcp-service", "0.1.0").tool[AppCtx, AddArgs, AddOut, Text](
    "add_item",
    "Append a non-empty item to durable state",
    fn(ctx, args)
      trimmed = args.item.trim
      return Error("item must not be empty") if trimmed.empty?
      Ok(AddOut(count: ctx.store.add_item(trimmed)))
    end
  ).tool_no_args[AppCtx, ListOut, Text](
    "list_items",
    "List all stored items",
    fn(ctx)
      Ok(ListOut(items: ctx.store.list_items))
    end
  )
end

fn build_router() : Web.Router(AppCtx)
  mcp_srv = build_mcp()
  Web.new[AppCtx]().get("/health", fn(_ctx, _wctx) HttpServer.text(200, "ok") end).post(
    "/mcp",
    fn(ctx, wctx)
      if not bearer_authorized?(wctx.request, ctx.bearer_token)
        return HttpServer.encoded_json_response(
          401,
          Json.Object({"error": Json.String("unauthorized")})
        ).with_header("WWW-Authenticate", "Bearer")
      end
      Mcp.handle(mcp_srv, ctx, wctx.request)
    end
  )
end

fn main(http: HttpServer, processes: Processes, env: Env, console: Console, store: ServiceStore)
  token = env.get("MCP_TOKEN") or stop "set MCP_TOKEN before starting"
  ctx = AppCtx(store: store, bearer_token: token)
  router = build_router()
  narrowed = http.allow_bind("127.0.0.1", 8080)
  listener = case narrowed.bind("127.0.0.1", 8080, None, 1024, 15.seconds)
    Ok(l): l
    Error(err): stop "#{err}"
  end
  console.print("mcp-service listening on 127.0.0.1:8080")
  case Web.serve(router, ctx, listener, processes)
    Ok(_): Unit
    Error(err): stop "#{err}"
  end
end

test "bearer auth rejects missing or wrong tokens and accepts valid MCP tool calls"
  store = Actor.start(ServiceStore)
  ctx = AppCtx(store: store, bearer_token: "secret-token-123")
  router = build_router()

  health = Web.handle(router, ctx, HttpServer.get("/health"))
  assert health.status == 200
  assert health.body_text == Some("ok")

  unauth_req = HttpServer.post("/mcp").with_bytes(
    "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}".bytes,
    "application/json"
  )
  assert Web.handle(router, ctx, unauth_req).status == 401

  wrong_req = unauth_req.with_header("Authorization", "Bearer wrong-token")
  assert Web.handle(router, ctx, wrong_req).status == 401

  init_req = HttpServer.post("/mcp").with_header("Authorization", "Bearer secret-token-123")
    .with_bytes(
      "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}".bytes,
      "application/json"
    )
  init_res = Web.handle(router, ctx, init_req)
  assert init_res.status == 200
  init_json = Json.parse(init_res.body_text or "") or stop "valid init json"
  assert init_json.path("result.serverInfo.name") == Some(Json.String("mcp-service"))

  call_req = HttpServer.post("/mcp").with_header("Authorization", "Bearer secret-token-123")
    .with_bytes(
      "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"add_item\",\"arguments\":{\"item\":\"alpha\"}}}"
        .bytes,
      "application/json"
    )
  call_res = Web.handle(router, ctx, call_req)
  assert call_res.status == 200
  assert store.list_items == ["alpha"]
end
