module Mcp
expose Server,
ToolSpec(..),
server,
tool,
tool_no_args,
tools_metadata,
handle_json,
handle,
http_handler
use HttpServer
use Json
use Web

enum InvokeError
  InvalidArguments(reason: Text)
end

struct ToolSpec
  name: Text
  description: Text
  input_schema: Json.Json
  output_schema: Json.Json
end

struct ToolEntry(C)
  spec: ToolSpec
  invoke: fn(C, Json.Json) : Result((Json.Json, Bool), InvokeError)
end

struct Server(C)
  name: Text
  version: Text
  tools: List(ToolEntry(C))
end

fn server[C](name: Text, version: Text) : Server(C)
  Server(name: name, version: version, tools: [])
end

fn strict_object_schema(sch: Json.Json) : Json.Json
  case sch
    Json.Object(entries):
      if entries.get("type") == Some(Json.String("object")) and
        entries.has?("properties") and
        not entries.has?("additionalProperties")
        Json.Object(entries.set("additionalProperties", Json.Boolean(false)))
      else
        sch
      end
    Json.Null | Json.Boolean(_) | Json.Number(_) | Json.String(_) | Json.Array(_): sch
  end
end

fn null_output_schema?(sch: Json.Json) : Bool
  case sch
    Json.Object(entries): entries.get("type") == Some(Json.String("null")) and entries.size == 1
    Json.Null | Json.Boolean(_) | Json.Number(_) | Json.String(_) | Json.Array(_): false
  end
end

fn normalize_output_schema(sch: Json.Json) : Json.Json
  return sch if null_output_schema?(sch)
  case sch
    Json.Object(entries):
      if entries.get("type") == Some(Json.String("object"))
        return sch
      end
      var wrapped: Map(Text, Json.Json) = {
        "type": Json.String("object"),
        "properties": Json.Object({"value": Json.Object(entries.remove("$defs"))}),
        "required": Json.Array([Json.String("value")])
      }
      if entries.get("$defs") is Some(defs)
        wrapped = wrapped.set("$defs", defs)
      end
      Json.Object(wrapped)
    Json.Null | Json.Boolean(_) | Json.Number(_) | Json.String(_) | Json.Array(_): Json.Object({
      "type": Json.String("object"),
      "properties": Json.Object({"value": sch}),
      "required": Json.Array([Json.String("value")])
    })
  end
end

fn tool[C, In, Out, Err](
  srv: Server(C),
  name: Text,
  description: Text,
  handler: fn(C, In) : Result(Out, Err)
) : Server(C)
  where In: Json, Out: Json, Err: Json
  in_sch = strict_object_schema(Json.schema[In]())
  out_sch = normalize_output_schema(Json.schema[Out]())
  spec = ToolSpec(
    name: name,
    description: description,
    input_schema: in_sch,
    output_schema: out_sch
  )
  var next = srv
  next.tools = srv.tools.append(
    ToolEntry(
      spec: spec,
      invoke: fn(ctx, raw_args)
        case Json.from_json_strict[In](raw_args)
          Error(Json.NotUtf8): Error(InvalidArguments(reason: "arguments are not valid UTF-8"))
          Error(Json.Syntax(e)): Error(
            InvalidArguments(reason: "invalid JSON at line #{e.line}, column #{e.column}")
          )
          Error(Json.Mismatch(path: path, message: message)):
            if path.empty?
              Error(InvalidArguments(reason: message))
            else
              Error(InvalidArguments(reason: "#{path}: #{message}"))
            end
          Ok(parsed):
            case handler(ctx, parsed)
              Ok(out): Ok((out.to_json, false))
              Error(err): Ok((err.to_json, true))
            end
        end
      end
    )
  )
  next
end

fn tool_no_args[C, Out, Err](
  srv: Server(C),
  name: Text,
  description: Text,
  handler: fn(C) : Result(Out, Err)
) : Server(C)
  where Out: Json, Err: Json
  empty_obj_schema = Json.Object({
    "type": Json.String("object"),
    "properties": Json.Object({}),
    "additionalProperties": Json.Boolean(false)
  })
  out_sch = normalize_output_schema(Json.schema[Out]())
  spec = ToolSpec(
    name: name,
    description: description,
    input_schema: empty_obj_schema,
    output_schema: out_sch
  )
  var next = srv
  next.tools = srv.tools.append(
    ToolEntry(
      spec: spec,
      invoke: fn(ctx, raw_args)
        case raw_args
          Json.Object(entries):
            if not entries.empty?
              return Error(InvalidArguments(reason: "unexpected arguments"))
            end
            case handler(ctx)
              Ok(out): Ok((out.to_json, false))
              Error(err): Ok((err.to_json, true))
            end
          Json.Null | Json.Boolean(_) | Json.Number(_) | Json.String(_) | Json.Array(_): Error(
            InvalidArguments(reason: "arguments must be an object")
          )
        end
      end
    )
  )
  next
end

fn tools_metadata[C](srv: Server(C)) : List(ToolSpec)
  srv.tools.map(fn(t) t.spec end)
end

fn rpc_result(id: Json.Json, result: Json.Json) : Json.Json
  Json.Object({"jsonrpc": Json.String("2.0"), "id": id, "result": result})
end

fn rpc_error(id: Json.Json, code: Int, message: Text) : Json.Json
  Json.Object({
    "jsonrpc": Json.String("2.0"),
    "id": id,
    "error": Json.Object({"code": Json.int(code), "message": Json.String(message)})
  })
end

fn valid_id?(v: Json.Json) : Bool
  case v
    Json.String(_) | Json.Number(_): true
    Json.Null | Json.Boolean(_) | Json.Array(_) | Json.Object(_): false
  end
end

fn format_tool_entry(spec: ToolSpec) : Json.Json
  var entry: Map(Text, Json.Json) = {
    "name": Json.String(spec.name),
    "description": Json.String(spec.description),
    "inputSchema": spec.input_schema
  }
  if not null_output_schema?(spec.output_schema)
    entry = entry.set("outputSchema", spec.output_schema)
  end
  Json.Object(entry)
end

fn format_call_result(payload: Json.Json, is_error?: Bool) : Json.Json
  if is_error?
    text_item = Json.Object({"type": Json.String("text"), "text": Json.String(payload.to_text)})
    return Json.Object({
      "content": Json.Array([text_item]),
      "structuredContent": Json.Object({"error": payload}),
      "isError": Json.Boolean(true)
    })
  end
  case payload
    Json.Null:
      text_item = Json.Object({"type": Json.String("text"), "text": Json.String("ok")})
      Json.Object({"content": Json.Array([text_item]), "isError": Json.Boolean(false)})
    Json.Object(_):
      text_item = Json.Object({"type": Json.String("text"), "text": Json.String(payload.to_text)})
      Json.Object({
        "content": Json.Array([text_item]),
        "structuredContent": payload,
        "isError": Json.Boolean(false)
      })
    Json.Boolean(_) | Json.Number(_) | Json.String(_) | Json.Array(_):
      wrapped = Json.Object({"value": payload})
      text_item = Json.Object({"type": Json.String("text"), "text": Json.String(wrapped.to_text)})
      Json.Object({
        "content": Json.Array([text_item]),
        "structuredContent": wrapped,
        "isError": Json.Boolean(false)
      })
  end
end

fn find_tool[C](tools: List(ToolEntry(C)), name: Text) : Option(ToolEntry(C))
  tools.find(fn(t) t.spec.name == name end)
end

fn handle_json[C](srv: Server(C), ctx: C, body_text: Text) : (Int, Text)
  doc = case Json.parse(body_text)
    Ok(v): v
    Error(_): return (200, rpc_error(Json.Null, -32700, "Parse error").to_text)
  end
  obj = case doc
    Json.Object(entries): entries
    Json.Null | Json.Boolean(_) | Json.Number(_) | Json.String(_) | Json.Array(_): return (
      200,
      rpc_error(Json.Null, -32600, "Invalid Request").to_text
    )
  end
  version_ok = obj.get("jsonrpc") == Some(Json.String("2.0"))
  method = case obj.get("method")
    Some(Json.String(m)): m
    None | Some(_): return (200, rpc_error(Json.Null, -32600, "Invalid Request").to_text)
  end
  if not version_ok
    return (200, rpc_error(Json.Null, -32600, "Invalid Request").to_text)
  end
  id_opt = obj.get("id")
  if id_opt is Some(id_val) and not valid_id?(id_val)
    return (200, rpc_error(Json.Null, -32600, "Invalid Request").to_text)
  end
  if id_opt == None
    return (202, "")
  end
  id = id_opt or Json.Null

  case method
    "initialize":
      res = Json.Object({
        "protocolVersion": Json.String("2025-06-18"),
        "capabilities": Json.Object({"tools": Json.Object({})}),
        "serverInfo": Json.Object({
          "name": Json.String(srv.name),
          "version": Json.String(srv.version)
        })
      })
      (200, rpc_result(id, res).to_text)
    "ping": (200, rpc_result(id, Json.Object({})).to_text)
    "tools/list":
      list_items = srv.tools.map(fn(t) format_tool_entry(t.spec) end)
      (200, rpc_result(id, Json.Object({"tools": Json.Array(list_items)})).to_text)
    "tools/call":
      params = case obj.get("params")
        Some(Json.Object(p)): p
        None | Some(_): return (200, rpc_error(id, -32602, "params must be an object").to_text)
      end
      tool_name = case params.get("name")
        Some(Json.String(n)): n
        None | Some(_): return (200, rpc_error(id, -32602, "missing tool name").to_text)
      end
      raw_args = case params.get("arguments")
        None: Json.Object({})
        Some(v): v
      end
      case find_tool(srv.tools, tool_name)
        None: (200, rpc_error(id, -32602, "unknown tool '#{tool_name}'").to_text)
        Some(entry):
          case entry.invoke(ctx, raw_args)
            Error(InvalidArguments(reason: msg)): (200, rpc_error(id, -32602, msg).to_text)
            Ok((payload, is_err)): (
              200,
              rpc_result(id, format_call_result(payload, is_err)).to_text
            )
          end
      end
    _: (200, rpc_error(id, -32601, "Method not found").to_text)
  end
end

fn supported_protocol_version?(ver: Text) : Bool
  v = ver.trim
  v.empty? or v == "2025-06-18" or v == "2025-03-26" or v == "2024-11-05" or v == "2025-11-25"
end

fn handle[C](srv: Server(C), ctx: C, req: HttpServer.Request) : HttpServer.Response
  if req.method != "POST"
    return HttpServer.encoded_json_response(
      405,
      Json.Object({"error": Json.String("method_not_allowed")})
    ).with_header("Allow", "POST")
  end
  if req.header("MCP-Protocol-Version") is Some(ver) and not supported_protocol_version?(ver)
    return HttpServer.encoded_json_response(
      400,
      Json.Object({"error": Json.String("unsupported_protocol_version")})
    )
  end
  body_txt = case req.body.decode_utf8
    Some(t): t
    None: return HttpServer.bytes(
      200,
      "application/json; charset=utf-8",
      rpc_error(Json.Null, -32700, "Parse error").to_text.bytes
    )
  end
  (status, out_body) = handle_json(srv, ctx, body_txt)
  if status == 202
    return HttpServer.response(202, [], "".bytes)
  end
  HttpServer.bytes(status, "application/json; charset=utf-8", out_body.bytes)
end

fn http_handler[C](srv: Server(C)) : fn(C, Web.Context) : HttpServer.Response
  fn(ctx, wctx)
    handle(srv, ctx, wctx.request)
  end
end

fn handle_json_never_corrupts_envelope(raw: Text) : Bool
  promise "handle_json returns either 202 empty or 200 valid JSON-RPC 2.0 response for any text"
    result
  end

  srv = server[Unit]("prop", "0.1.0")
  (status, body) = handle_json(srv, Unit, raw)
  if status == 202
    body.empty?
  else if status == 200
    case Json.parse(body)
      Ok(Json.Object(entries)): entries.get("jsonrpc") == Some(Json.String("2.0")) and (
        entries.has?("result") or entries.has?("error")
      )
      else: false
    end
  else
    false
  end
end

fn ping_round_trip(id_text: Text) : Bool
  promise "JSON-RPC ping echoes back the exact request id"
    result
  end

  srv = server[Unit]("prop", "0.1.0")
  req = Json.Object({
    "jsonrpc": Json.String("2.0"),
    "id": Json.String(id_text),
    "method": Json.String("ping")
  })
  (status, body) = handle_json(srv, Unit, req.to_text)
  status == 200 and
    case Json.parse(body)
      Ok(Json.Object(entries)): entries.get("id") == Some(Json.String(id_text)) and
        entries.get("result") == Some(Json.Object({}))
      else: false
    end
end

fn output_schema_and_call_result_laws(kind: Text, is_err: Bool) : Bool
  promise "normalize_output_schema is idempotent and format_call_result preserves isError and content"
    result
  end

  sample = Json.Object({"type": Json.String(kind)})
  norm = normalize_output_schema(sample)
  norm_ok = (
    null_output_schema?(norm) or (
      case norm
        Json.Object(entries): entries.get("type") == Some(Json.String("object"))
        else: false
      end
    )
  ) and
    normalize_output_schema(norm) == norm
  res = format_call_result(Json.String(kind), is_err)
  res_ok = case res
    Json.Object(entries): entries.get("content") is Some(Json.Array(_)) and
      entries.get("isError") == Some(Json.Boolean(is_err))
    else: false
  end
  norm_ok and res_ok
end

struct AddArgs
  a: Int
  b: Int
end

struct AddOut
  sum: Int
end

enum MathErr
  NegativeOperand(val: Int)
end

enum NoteErr
  Db(detail: Text)
end

enum NoErr
  Impossible
end

struct NoteIn
  title: Text
end

struct NoteOut
  count: Int
end

struct McpTestCtx
  sql: Sqlite
end

fn note_count(sql: Sqlite) : Result(Int, NoteErr)
  conn = case sql.open("mcp.sqlite")
    Ok(d): d
    Error(e): return Error(Db(detail: "#{e}"))
  end
  rows = case conn.query("SELECT COUNT(*) FROM notes", [])
    Ok(r): r
    Error(e): return Error(Db(detail: "#{e}"))
  end
  row = rows.rows.first or return Error(Db(detail: "missing count row"))
  cell = row.first or return Error(Db(detail: "missing count cell"))
  case cell
    Sqlite.Integer(n): Ok(n)
    else: Error(Db(detail: "non-integer count"))
  end
end

fn mcp_post(srv: Server(McpTestCtx), ctx: McpTestCtx, body: Text) : Json.Json
  req = HttpServer.post("/mcp").with_bytes(body.bytes, "application/json")
  res = handle(srv, ctx, req)
  assert res.status == 200
  Json.parse(res.body_text or "") or stop "invalid json response"
end

test "Mcp handles initialize, ping, tools/list, and tools/call over pure and Sqlite"
  sql = Sqlite.in_memory()
  db = sql.open("mcp.sqlite") or stop "open"
  _ = db.run("CREATE TABLE notes (title TEXT NOT NULL) STRICT", []) or stop "ddl"
  ctx = McpTestCtx(sql: sql)

  srv = server[McpTestCtx]("demo-mcp", "0.1.0").tool[McpTestCtx, AddArgs, AddOut, MathErr](
    "add",
    "Add two non-negative ints",
    fn(_c, args)
      return Error(NegativeOperand(val: args.a)) if args.a < 0
      return Error(NegativeOperand(val: args.b)) if args.b < 0
      Ok(AddOut(sum: args.a + args.b))
    end
  ).tool[McpTestCtx, NoteIn, NoteOut, NoteErr](
    "add_note",
    "Insert a note into SQLite and count notes",
    fn(c, args)
      conn = case c.sql.open("mcp.sqlite")
        Ok(d): d
        Error(e): return Error(Db(detail: "#{e}"))
      end
      case conn.run("INSERT INTO notes (title) VALUES (?)", [Sqlite.String(args.title)])
        Ok(_): Unit
        Error(e): return Error(Db(detail: "#{e}"))
      end
      total = try note_count(c.sql)
      Ok(NoteOut(count: total))
    end
  ).tool_no_args[McpTestCtx, NoteOut, NoteErr](
    "count",
    "Read current note count",
    fn(c)
      total = try note_count(c.sql)
      Ok(NoteOut(count: total))
    end
  )

  init_res = mcp_post(
    srv,
    ctx,
    "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}"
  )
  assert init_res.path("result.serverInfo.name") == Some(Json.String("demo-mcp"))

  notif_res = handle(
    srv,
    ctx,
    HttpServer.post("/mcp").with_bytes(
      "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}".bytes,
      "application/json"
    )
  )
  assert notif_res.status == 202

  ping_res = mcp_post(srv, ctx, "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}")
  assert ping_res.path("result") == Some(Json.Object({}))

  list_res = mcp_post(srv, ctx, "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/list\"}")
  tools_arr = case list_res.path("result.tools")
    Some(Json.Array(items)): items
    None | Some(_): stop "missing tools list"
  end
  assert tools_arr.size == 3
  first_tool = tools_arr.first or stop "first"
  assert first_tool.text_at("name") == Some("add")
  assert first_tool.path("inputSchema.type") == Some(Json.String("object"))
  assert first_tool.path("outputSchema.type") == Some(Json.String("object"))

  ok_call = mcp_post(
    srv,
    ctx,
    "{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"tools/call\",\"params\":{\"name\":\"add\",\"arguments\":{\"a\":3,\"b\":4}}}"
  )
  assert ok_call.path("result.isError") == Some(Json.Boolean(false))
  assert ok_call.path("result.structuredContent.sum") == Some(Json.int(7))

  err_call = mcp_post(
    srv,
    ctx,
    "{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"tools/call\",\"params\":{\"name\":\"add\",\"arguments\":{\"a\":-1,\"b\":2}}}"
  )
  assert err_call.path("result.isError") == Some(Json.Boolean(true))

  bad_args = mcp_post(
    srv,
    ctx,
    "{\"jsonrpc\":\"2.0\",\"id\":6,\"method\":\"tools/call\",\"params\":{\"name\":\"add\",\"arguments\":{\"a\":1,\"b\":2,\"extra\":9}}}"
  )
  assert bad_args.path("error.code") == Some(Json.int(-32602))

  note_call = mcp_post(
    srv,
    ctx,
    "{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"tools/call\",\"params\":{\"name\":\"add_note\",\"arguments\":{\"title\":\"hello\"}}}"
  )
  assert note_call.path("result.structuredContent.count") == Some(Json.int(1))

  cnt_call = mcp_post(
    srv,
    ctx,
    "{\"jsonrpc\":\"2.0\",\"id\":8,\"method\":\"tools/call\",\"params\":{\"name\":\"count\"}}"
  )
  assert cnt_call.path("result.structuredContent.count") == Some(Json.int(1))

  router = Web.new[McpTestCtx]().post("/mcp", http_handler(srv))
  via_router = Web.handle(
    router,
    ctx,
    HttpServer.post("/mcp").with_bytes(
      "{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"ping\"}".bytes,
      "application/json"
    )
  )
  assert via_router.status == 200

  map_srv = server[Unit]("map-mcp", "0.1.0").tool[Unit, Map(Text, Int), Int, NoErr](
    "sum_map",
    "Sum map values",
    fn(_c, m)
      var acc = 0
      for (_k, v) in m.entries
        acc += v
      end
      Ok(acc)
    end
  ).tool_no_args[Unit, Unit, NoErr]("noop", "Returns unit", fn(_c) Ok(Unit) end)
  (_, list_txt) = handle_json(
    map_srv,
    Unit,
    "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}"
  )
  list_json = Json.parse(list_txt) or stop "parse map tools"
  map_tools = case list_json.path("result.tools")
    Some(Json.Array(items)): items
    None | Some(_): stop "tools arr"
  end
  sum_entry = map_tools.first or stop "sum_entry"
  assert sum_entry.path("inputSchema.additionalProperties.type") == Some(Json.String("integer"))
  assert sum_entry.path("outputSchema.type") == Some(Json.String("object"))
  assert sum_entry.path("outputSchema.properties.value.type") == Some(Json.String("integer"))
  noop_entry = map_tools.get(1) or stop "noop_entry"
  assert noop_entry.get("outputSchema") == None

  (null_id_st, null_id_txt) = handle_json(
    map_srv,
    Unit,
    "{\"jsonrpc\":\"2.0\",\"id\":null,\"method\":\"ping\"}"
  )
  assert null_id_st == 200
  null_id_json = Json.parse(null_id_txt) or stop "parse null id"
  assert null_id_json.path("error.code") == Some(Json.int(-32600))

  (custom_notif_st, custom_notif_txt) = handle_json(
    map_srv,
    Unit,
    "{\"jsonrpc\":\"2.0\",\"method\":\"custom/event\"}"
  )
  assert custom_notif_st == 202 and custom_notif_txt.empty?

  init_http = handle(
    map_srv,
    Unit,
    HttpServer.post("/mcp").with_bytes(
      "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\"}".bytes,
      "application/json"
    )
  )
  assert init_http.status == 200
  assert init_http.header("Mcp-Session-Id") == None
  stateless_ping = handle(
    map_srv,
    Unit,
    HttpServer.post("/mcp").with_bytes(
      "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}".bytes,
      "application/json"
    )
  )
  assert stateless_ping.status == 200
end
