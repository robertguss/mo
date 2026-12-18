module Web
expose Context(..),
ParamError(..),
RouteDoc(..),
Router,
new,
route,
get,
post,
put,
patch,
delete,
get_json,
post_json,
post_json_status,
put_json,
patch_json,
delete_json,
ws,
sse,
scope,
wrap,
cors,
static_dir,
static_response,
openapi_spec,
openapi_docs_html,
with_openapi,
handle,
serve_exchange,
serve,
start,
path_param,
path_int,
path_bool,
path_text,
query_text,
query_int,
query_bool,
optional_query_text,
optional_query_int,
optional_query_bool,
to_response,
json_result,
map_errors,
domain_error,
decode_json_body,
body_decode_error,
param_error_response
use Crypto
use HttpServer
use Json
use Url

struct Context
  request: HttpServer.Request
  params: Map(Text, Text)
  tail: Text
  matched_route: Text
end

enum ParamError
  MissingParam(name: Text)
  InvalidParam(name: Text, expected: Text, value: Text)
end

struct RouteDoc
  method: Text
  path: Text
  summary: Text
  request_schema: Option(Json.Json)
  response_schema: Option(Json.Json)
  success_status: Int
end

enum RouteSegment
  Literal(Text)
  Param(Text)
  Wildcard(Text)
end

struct RouteEntry(C)
  method: Text
  path: Text
  segments: List(RouteSegment)
  handler: fn(C, Context) : HttpServer.Response
end

struct WsRoute(C)
  path: Text
  segments: List(RouteSegment)
  middlewares: List(fn(C, Context, fn(C, Context) : HttpServer.Response) : HttpServer.Response)
  handler: fn(C, Context, HttpServer.WebSocket) : Unit
end

struct SseRoute(C)
  path: Text
  segments: List(RouteSegment)
  middlewares: List(fn(C, Context, fn(C, Context) : HttpServer.Response) : HttpServer.Response)
  handler: fn(C, Context, HttpServer.SseStream) : Unit
end

struct ScopeEntry(C)
  prefix: Text
  middlewares: List(fn(C, Context, fn(C, Context) : HttpServer.Response) : HttpServer.Response)
end

struct Router(C)
  routes: List(RouteEntry(C))
  ws_routes: List(WsRoute(C))
  sse_routes: List(SseRoute(C))
  middlewares: List(fn(C, Context, fn(C, Context) : HttpServer.Response) : HttpServer.Response)
  scopes: List(ScopeEntry(C))
  docs: List(RouteDoc)
  openapi_meta: Option((Text, Text))
end

fn new[C]() : Router(C)
  Router(
    routes: [],
    ws_routes: [],
    sse_routes: [],
    middlewares: [],
    scopes: [],
    docs: [],
    openapi_meta: None
  )
end

fn normalize_path(path: Text) : Text
  promise "normalized paths start with a slash and normalize idempotently"
    result.starts_with?("/") and normalize_path(result) == result
  end

  var out = path.trim
  return "/" if out.empty?
  if not out.starts_with?("/")
    out = "/#{out}"
  end
  while out.byte_count > 1 and out.ends_with?("/")
    out = (out.drop_suffix("/") or break).trim
    if not out.starts_with?("/")
      out = "/#{out}"
    end
  end
  out
end

fn join_scope_path(prefix: Text, path: Text) : Text
  p = normalize_path(prefix)
  sub = path.trim
  return p if sub.empty? or sub == "/"
  clean_sub = normalize_path(sub)
  if p == "/"
    clean_sub
  else
    "#{p}#{clean_sub}"
  end
end

fn route[C](
  router: Router(C),
  method: Text,
  path: Text,
  handler: fn(C, Context) : HttpServer.Response
) : Router(C)
  norm = normalize_path(path)
  var next = router
  next.routes = router.routes.append(
    RouteEntry(
      method: method.ascii_uppercase,
      path: norm,
      segments: compile_segments(norm),
      handler: handler
    )
  )
  next
end

fn get[C](router: Router(C), path: Text, handler: fn(C, Context) : HttpServer.Response) : Router(C)
  route(router, "GET", path, handler)
end

fn post[C](router: Router(C), path: Text, handler: fn(C, Context) : HttpServer.Response) : Router(C)
  route(router, "POST", path, handler)
end

fn put[C](router: Router(C), path: Text, handler: fn(C, Context) : HttpServer.Response) : Router(C)
  route(router, "PUT", path, handler)
end

fn patch[C](router: Router(C), path: Text, handler: fn(C, Context) : HttpServer.Response) : Router(
  C
)
  route(router, "PATCH", path, handler)
end

fn delete[C](router: Router(C), path: Text, handler: fn(C, Context) : HttpServer.Response) : Router(
  C
)
  route(router, "DELETE", path, handler)
end

fn ws[C](router: Router(C), path: Text, handler: fn(C, Context, HttpServer.WebSocket) : Unit) : Router(
  C
)
  norm = normalize_path(path)
  var next = router
  next.ws_routes = router.ws_routes.append(
    WsRoute(path: norm, segments: compile_segments(norm), middlewares: [], handler: handler)
  )
  next
end

fn sse[C](router: Router(C), path: Text, handler: fn(C, Context, HttpServer.SseStream) : Unit) : Router(
  C
)
  norm = normalize_path(path)
  var next = router
  next.sse_routes = router.sse_routes.append(
    SseRoute(path: norm, segments: compile_segments(norm), middlewares: [], handler: handler)
  )
  next
end

fn wrap[C](
  router: Router(C),
  middleware: fn(C, Context, fn(C, Context) : HttpServer.Response) : HttpServer.Response
) : Router(C)
  var next = router
  next.middlewares = router.middlewares.append(middleware)
  next
end

fn apply_middlewares_chain[C](
  middlewares: List(fn(C, Context, fn(C, Context) : HttpServer.Response) : HttpServer.Response),
  base: fn(C, Context) : HttpServer.Response,
  idx: Int,
  ctx: C,
  wctx: Context
) : HttpServer.Response
  case middlewares.get(idx)
    None: base(ctx, wctx)
    Some(mw): mw(
      ctx,
      wctx,
      fn(next_ctx, next_wctx)
        apply_middlewares_chain(middlewares, base, idx + 1, next_ctx, next_wctx)
      end
    )
  end
end

fn wrap_handler_with_middlewares[C](
  middlewares: List(fn(C, Context, fn(C, Context) : HttpServer.Response) : HttpServer.Response),
  base: fn(C, Context) : HttpServer.Response
) : fn(C, Context) : HttpServer.Response
  return base if middlewares.empty?
  fn(ctx, wctx)
    apply_middlewares_chain(middlewares, base, 0, ctx, wctx)
  end
end

fn scope[C](router: Router(C), prefix: Text, sub: Router(C)) : Router(C)
  var next = router
  norm_prefix = normalize_path(prefix)
  prefix_segs = compile_segments(norm_prefix)
  if not sub.middlewares.empty?
    next.scopes = next.scopes.append(ScopeEntry(prefix: norm_prefix, middlewares: sub.middlewares))
  end
  for sc in sub.scopes
    next.scopes = next.scopes.append(
      ScopeEntry(
        prefix: join_scope_path(norm_prefix, sc.prefix),
        middlewares: sub.middlewares.concat(sc.middlewares)
      )
    )
  end
  for entry in sub.routes
    wrapped = wrap_handler_with_middlewares(sub.middlewares, entry.handler)
    next.routes = next.routes.append(
      RouteEntry(
        method: entry.method,
        path: join_scope_path(norm_prefix, entry.path),
        segments: prefix_segs.concat(entry.segments),
        handler: wrapped
      )
    )
  end
  for w in sub.ws_routes
    next.ws_routes = next.ws_routes.append(
      WsRoute(
        path: join_scope_path(norm_prefix, w.path),
        segments: prefix_segs.concat(w.segments),
        middlewares: sub.middlewares.concat(w.middlewares),
        handler: w.handler
      )
    )
  end
  for s in sub.sse_routes
    next.sse_routes = next.sse_routes.append(
      SseRoute(
        path: join_scope_path(norm_prefix, s.path),
        segments: prefix_segs.concat(s.segments),
        middlewares: sub.middlewares.concat(s.middlewares),
        handler: s.handler
      )
    )
  end
  for doc in sub.docs
    next.docs = next.docs.append(
      RouteDoc(
        method: doc.method,
        path: join_scope_path(norm_prefix, doc.path),
        summary: doc.summary,
        request_schema: doc.request_schema,
        response_schema: doc.response_schema,
        success_status: doc.success_status
      )
    )
  end
  next
end

fn split_normalized_segments(norm: Text) : List(Text)
  return [] if norm == "/"
  stripped = norm.drop_prefix("/") or norm
  stripped.split("/")
end

fn split_segments(path: Text) : List(Text)
  split_normalized_segments(normalize_path(path))
end

fn compile_segments(norm_path: Text) : List(RouteSegment)
  var out: List(RouteSegment) = []
  for seg in split_normalized_segments(norm_path)
    if seg.starts_with?("*")
      out = out.append(Wildcard(seg.drop_prefix("*") or "tail"))
    else if seg.starts_with?(":")
      out = out.append(Param(seg.drop_prefix(":") or ""))
    else
      out = out.append(Literal(seg))
    end
  end
  out
end

fn match_segments(template: List(RouteSegment), a_segs: List(Text)) : Option(
  (Map(Text, Text), Text)
)
  var params: Map(Text, Text) = {}
  var i = 0
  t_len = template.size
  a_len = a_segs.size
  while i < t_len
    t_seg = template.get(i) or return None
    case t_seg
      Wildcard(name):
        var decoded_rest: List(Text) = []
        var j = i
        while j < a_len
          seg = a_segs.get(j) or return None
          dec = try Url.percent_decode(seg)
          decoded_rest = decoded_rest.append(dec)
          j += 1
        end
        tail_val = decoded_rest.join("/")
        if not name.empty?
          params = params.set(name, tail_val)
        end
        return Some((params, tail_val))
      Param(name):
        a_seg = try a_segs.get(i)
        dec = try Url.percent_decode(a_seg)
        params = params.set(name, dec)
      Literal(expected):
        a_seg = try a_segs.get(i)
        return None if expected != a_seg
    end
    i += 1
  end
  return None if a_len != t_len
  Some((params, ""))
end

fn path_param(ctx: Context, name: Text) : Result(Text, ParamError)
  case ctx.params.get(name)
    Some(val): Ok(val)
    None: Error(MissingParam(name: name))
  end
end

fn path_text(ctx: Context, name: Text) : Result(Text, ParamError)
  path_param(ctx, name)
end

fn path_int(ctx: Context, name: Text) : Result(Int, ParamError)
  raw = try path_param(ctx, name)
  case raw.to_int
    Some(n): Ok(n)
    None: Error(InvalidParam(name: name, expected: "Int", value: raw))
  end
end

fn path_bool(ctx: Context, name: Text) : Result(Bool, ParamError)
  raw = try path_param(ctx, name)
  case raw
    "true": Ok(true)
    "false": Ok(false)
    _: Error(InvalidParam(name: name, expected: "Bool", value: raw))
  end
end

fn query_text(ctx: Context, name: Text) : Result(Text, ParamError)
  case ctx.request.query_param(name)
    Some(val): Ok(val)
    None: Error(MissingParam(name: name))
  end
end

fn query_int(ctx: Context, name: Text) : Result(Int, ParamError)
  raw = try query_text(ctx, name)
  case raw.to_int
    Some(n): Ok(n)
    None: Error(InvalidParam(name: name, expected: "Int", value: raw))
  end
end

fn query_bool(ctx: Context, name: Text) : Result(Bool, ParamError)
  raw = try query_text(ctx, name)
  case raw
    "true": Ok(true)
    "false": Ok(false)
    _: Error(InvalidParam(name: name, expected: "Bool", value: raw))
  end
end

fn optional_query_text(ctx: Context, name: Text) : Option(Text)
  ctx.request.query_param(name)
end

fn optional_query_int(ctx: Context, name: Text) : Result(Option(Int), ParamError)
  case ctx.request.query_param(name)
    None: Ok(None)
    Some(raw):
      case raw.to_int
        Some(n): Ok(Some(n))
        None: Error(InvalidParam(name: name, expected: "Int", value: raw))
      end
  end
end

fn optional_query_bool(ctx: Context, name: Text) : Result(Option(Bool), ParamError)
  case ctx.request.query_param(name)
    None: Ok(None)
    Some("true"): Ok(Some(true))
    Some("false"): Ok(Some(false))
    Some(raw): Error(InvalidParam(name: name, expected: "Bool", value: raw))
  end
end

fn param_error_response(err: ParamError) : HttpServer.Response
  case err
    MissingParam(name: name): HttpServer.encoded_json_response(
      400,
      Json.Object({"error": Json.String("missing_param"), "param": Json.String(name)})
    )
    InvalidParam(name: name, expected: expected, value: value): HttpServer.encoded_json_response(
      400,
      Json.Object({
        "error": Json.String("invalid_param"),
        "param": Json.String(name),
        "expected": Json.String(expected),
        "value": Json.String(value)
      })
    )
  end
end

fn body_decode_error(err: Json.JsonDecodeError) : HttpServer.Response
  case err
    Json.NotUtf8: HttpServer.encoded_json_response(
      400,
      Json.Object({"error": Json.String("invalid_utf8")})
    )
    Json.Syntax(e): HttpServer.encoded_json_response(
      400,
      Json.Object({
        "error": Json.String("invalid_json"),
        "line": Json.int(e.line),
        "column": Json.int(e.column)
      })
    )
    Json.Mismatch(path: path, message: message): HttpServer.encoded_json_response(
      400,
      Json.Object({
        "error": Json.String("invalid_body"),
        "path": Json.String(path),
        "message": Json.String(message)
      })
    )
  end
end

fn decode_json_body[T](req: HttpServer.Request) : Result(T, HttpServer.Response) where T: Json
  case req.body.decode_utf8
    None: Error(body_decode_error(Json.NotUtf8))
    Some(txt):
      case Json.decode_strict[T](txt)
        Ok(val): Ok(val)
        Error(err): Error(body_decode_error(err))
      end
  end
end

fn domain_error[E](status: Int, err: E) : HttpServer.Response where E: Json
  HttpServer.encoded_json_response(status, Json.Object({"error": err.to_json}))
end

fn to_response[T, E](
  res: Result(T, E),
  on_ok: fn(T) : HttpServer.Response,
  on_err: fn(E) : HttpServer.Response
) : HttpServer.Response
  case res
    Ok(v): on_ok(v)
    Error(e): on_err(e)
  end
end

fn json_result[T, E](res: Result(T, E), status: Int, on_err: fn(E) : HttpServer.Response) : HttpServer
  .Response
  where T: Json
  case res
    Ok(v): HttpServer.json_status(status, v)
    Error(e): on_err(e)
  end
end

fn map_errors[T, E](res: Result(T, E), status_of: fn(E) : Int) : HttpServer.Response
  where T: Json, E: Json
  case res
    Ok(v): HttpServer.json_status(200, v)
    Error(e): domain_error(status_of(e), e)
  end
end

fn get_json[C, Out, Err](
  router: Router(C),
  path: Text,
  summary: Text,
  handler: fn(C, Context) : Result(Out, Err),
  on_err: fn(Err) : HttpServer.Response
) : Router(C)
  where Out: Json
  norm = normalize_path(path)
  out_sch = Json.schema[Out]()
  var next = route(
    router,
    "GET",
    norm,
    fn(ctx, wctx)
      case handler(ctx, wctx)
        Ok(out): HttpServer.json_status(200, out)
        Error(err): on_err(err)
      end
    end
  )
  next.docs = next.docs.append(
    RouteDoc(
      method: "GET",
      path: norm,
      summary: summary,
      request_schema: None,
      response_schema: Some(out_sch),
      success_status: 200
    )
  )
  next
end

fn typed_body_route[C, In, Out, Err](
  router: Router(C),
  method: Text,
  path: Text,
  summary: Text,
  success_status: Int,
  handler: fn(C, Context, In) : Result(Out, Err),
  on_err: fn(Err) : HttpServer.Response
) : Router(C)
  where In: Json, Out: Json
  norm = normalize_path(path)
  in_sch = Json.schema[In]()
  out_sch = Json.schema[Out]()
  var next = route(
    router,
    method,
    norm,
    fn(ctx, wctx)
      case decode_json_body[In](wctx.request)
        Error(bad_res): bad_res
        Ok(body):
          case handler(ctx, wctx, body)
            Ok(out): HttpServer.json_status(success_status, out)
            Error(err): on_err(err)
          end
      end
    end
  )
  next.docs = next.docs.append(
    RouteDoc(
      method: method.ascii_uppercase,
      path: norm,
      summary: summary,
      request_schema: Some(in_sch),
      response_schema: Some(out_sch),
      success_status: success_status
    )
  )
  next
end

fn post_json[C, In, Out, Err](
  router: Router(C),
  path: Text,
  summary: Text,
  handler: fn(C, Context, In) : Result(Out, Err),
  on_err: fn(Err) : HttpServer.Response
) : Router(C)
  where In: Json, Out: Json
  typed_body_route(router, "POST", path, summary, 200, handler, on_err)
end

fn post_json_status[C, In, Out, Err](
  router: Router(C),
  path: Text,
  summary: Text,
  success_status: Int,
  handler: fn(C, Context, In) : Result(Out, Err),
  on_err: fn(Err) : HttpServer.Response
) : Router(C)
  where In: Json, Out: Json
  typed_body_route(router, "POST", path, summary, success_status, handler, on_err)
end

fn put_json[C, In, Out, Err](
  router: Router(C),
  path: Text,
  summary: Text,
  handler: fn(C, Context, In) : Result(Out, Err),
  on_err: fn(Err) : HttpServer.Response
) : Router(C)
  where In: Json, Out: Json
  typed_body_route(router, "PUT", path, summary, 200, handler, on_err)
end

fn patch_json[C, In, Out, Err](
  router: Router(C),
  path: Text,
  summary: Text,
  handler: fn(C, Context, In) : Result(Out, Err),
  on_err: fn(Err) : HttpServer.Response
) : Router(C)
  where In: Json, Out: Json
  typed_body_route(router, "PATCH", path, summary, 200, handler, on_err)
end

fn delete_json[C, Out, Err](
  router: Router(C),
  path: Text,
  summary: Text,
  handler: fn(C, Context) : Result(Out, Err),
  on_err: fn(Err) : HttpServer.Response
) : Router(C)
  where Out: Json
  norm = normalize_path(path)
  out_sch = Json.schema[Out]()
  var next = route(
    router,
    "DELETE",
    norm,
    fn(ctx, wctx)
      case handler(ctx, wctx)
        Ok(out): HttpServer.json_status(200, out)
        Error(err): on_err(err)
      end
    end
  )
  next.docs = next.docs.append(
    RouteDoc(
      method: "DELETE",
      path: norm,
      summary: summary,
      request_schema: None,
      response_schema: Some(out_sch),
      success_status: 200
    )
  )
  next
end

fn cors[C](origin: Text) : fn(C, Context, fn(C, Context) : HttpServer.Response) : HttpServer
  .Response
  fn(ctx, wctx, next)
    if wctx.request.method == "OPTIONS"
      return HttpServer.response(
        204,
        [
          ("Access-Control-Allow-Origin", origin),
          ("Access-Control-Allow-Methods", "GET, POST, PUT, PATCH, DELETE, OPTIONS"),
          ("Access-Control-Allow-Headers", "Authorization, Content-Type")
        ],
        "".bytes
      )
    end
    res = next(ctx, wctx)
    return res if origin.empty?
    res.with_header("Access-Control-Allow-Origin", origin)
  end
end

fn static_mime_type(rel_path: Text) : Text
  low = rel_path.ascii_lowercase
  return "application/manifest+json" if low.ends_with?(".webmanifest")
  return "text/javascript; charset=utf-8" if low.ends_with?(".mjs") or low.ends_with?(".js")
  return "text/css; charset=utf-8" if low.ends_with?(".css")
  return "text/html; charset=utf-8" if low.ends_with?(".html")
  return "application/json" if low.ends_with?(".json") or low.ends_with?(".map")
  return "image/svg+xml" if low.ends_with?(".svg")
  return "image/png" if low.ends_with?(".png")
  return "image/jpeg" if low.ends_with?(".jpeg") or low.ends_with?(".jpg")
  return "image/webp" if low.ends_with?(".webp")
  return "image/x-icon" if low.ends_with?(".ico")
  return "font/woff2" if low.ends_with?(".woff2")
  return "font/woff" if low.ends_with?(".woff")
  return "text/plain; charset=utf-8" if low.ends_with?(".txt")
  "application/octet-stream"
end

fn is_fingerprint_token?(tok: Text) : Bool
  len = tok.byte_count
  return false if len < 8 or len > 64
  var has_digit = false
  var has_alpha = false
  for ch in tok.chars
    if ch.ascii_digit?
      has_digit = true
    else if ch.ascii_letter?
      has_alpha = true
    else if ch != '_'
      return false
    end
  end
  has_digit and has_alpha
end

fn static_fingerprinted?(rel_path: Text) : Bool
  segs = rel_path.split("/")
  leaf = segs.last or rel_path
  dot_parts = leaf.split(".")
  return false if dot_parts.size < 2
  if dot_parts.size >= 3
    mid = dot_parts.get(dot_parts.size - 2) or ""
    return true if is_fingerprint_token?(mid)
  end
  stem = dot_parts.take(dot_parts.size - 1).join(".")
  dash_parts = stem.split("-")
  if dash_parts.size >= 2
    last_tok = dash_parts.last or ""
    return true if is_fingerprint_token?(last_tok)
  end
  false
end

fn static_etag_bytes(content: Bytes) : Text
  digest = Crypto.sha256(content).slice(0, 16).to_hex
  "\"#{content.size}-#{digest}\""
end

fn etag_matches?(inm_values: List(Text), etag: Text) : Bool
  for raw in inm_values
    for item in raw.split(",")
      cand = item.trim
      return true if cand == "*"
      stripped = cand.drop_prefix("W/") or cand
      return true if stripped == etag
    end
  end
  false
end

fn valid_static_subpath?(sub: Text) : Bool
  promise "valid static subpaths never contain dot-dot traversal, backslashes, or NUL bytes"
    not result or (
      not sub.starts_with?("/") and
        not sub.contains?("\\") and
        not sub.contains?("\u{0}") and
        not sub.split("/").contains?("..")
    )
  end

  return false if sub.empty? or sub.starts_with?("/") or sub.ends_with?("/")
  return false if sub.contains?("\\") or sub.contains?("\u{0}")
  for seg in sub.split("/")
    return false if seg.empty? or seg == "." or seg == ".."
  end
  true
end

fn static_response(files: ReadFiles, rel_dir: Text, sub_path: Text, req: HttpServer.Request) : HttpServer
  .Response
  if req.method != "GET" and req.method != "HEAD"
    return HttpServer.encoded_json_response(
      405,
      Json.Object({"error": Json.String("method_not_allowed")})
    ).with_header("Allow", "GET, HEAD")
  end
  if not valid_static_subpath?(sub_path)
    return HttpServer.encoded_json_response(404, Json.Object({"error": Json.String("not_found")}))
  end
  clean_dir = rel_dir.drop_suffix("/") or rel_dir
  full_rel = if clean_dir.empty? or clean_dir == ".": sub_path else: "#{clean_dir}/#{sub_path}"
  case files.read_bytes(full_rel)
    Error(_): HttpServer.encoded_json_response(
      404,
      Json.Object({"error": Json.String("not_found")})
    )
    Ok(content):
      etag = static_etag_bytes(content)
      cache_ctrl = if static_fingerprinted?(sub_path)
        "public, max-age=31536000, immutable"
      else
        "public, max-age=0, must-revalidate"
      end
      inm = req.headers_named("If-None-Match")
      if etag_matches?(inm, etag)
        return HttpServer.response(
          304,
          [("ETag", etag), ("Cache-Control", cache_ctrl), ("X-Content-Type-Options", "nosniff")],
          "".bytes
        )
      end
      body_bytes = if req.method == "HEAD": "".bytes else: content
      base_headers = [
        ("Content-Type", static_mime_type(sub_path)),
        ("ETag", etag),
        ("Cache-Control", cache_ctrl),
        ("X-Content-Type-Options", "nosniff")
      ]
      hdrs = if req.method == "HEAD"
        base_headers.append(("Content-Length", "#{content.size}"))
      else
        base_headers
      end
      HttpServer.response(200, hdrs, body_bytes)
  end
end

fn static_dir[C](router: Router(C), prefix: Text, rel_dir: Text, get_files: fn(C) : ReadFiles) : Router(
  C
)
  pattern = join_scope_path(prefix, "/*filepath")
  route(
    router,
    "GET",
    pattern,
    fn(ctx, wctx)
      static_response(get_files(ctx), rel_dir, wctx.tail, wctx.request)
    end
  )
end

fn rewrite_schema_refs(node: Json.Json) : Json.Json
  case node
    Json.Object(entries):
      var out: Map(Text, Json.Json) = {}
      for (k, v) in entries.entries
        if k == "$ref"
          case v
            Json.String(r):
              rewritten = case r.drop_prefix("#/$defs/")
                Some(name): "#/components/schemas/#{name}"
                None: r
              end
              out = out.set(k, Json.String(rewritten))
            Json.Null | Json.Boolean(_) | Json.Number(_) | Json.Array(_) | Json.Object(_): out = out
              .set(k, v)
          end
        else
          out = out.set(k, rewrite_schema_refs(v))
        end
      end
      Json.Object(out)
    Json.Array(items): Json.Array(items.map(rewrite_schema_refs))
    Json.Null | Json.Boolean(_) | Json.Number(_) | Json.String(_): node
  end
end

fn extract_schema_defs(schema: Json.Json, components: Map(Text, Json.Json)) : (
  Json.Json,
  Map(Text, Json.Json)
)
  var next_comp = components
  case schema
    Json.Object(entries):
      if entries.get("$defs") is Some(Json.Object(defs))
        for (k, v) in defs.entries
          next_comp = next_comp.set(k, rewrite_schema_refs(v))
        end
      end
      stripped = entries.remove("$defs")
      (rewrite_schema_refs(Json.Object(stripped)), next_comp)
    Json.Null | Json.Boolean(_) | Json.Number(_) | Json.String(_) | Json.Array(_): (
      schema,
      next_comp
    )
  end
end

fn openapi_path_and_params(template: Text) : (Text, List(Json.Json))
  segs = split_segments(template)
  return ("/", []) if segs.empty?
  var out_segs: List(Text) = []
  var params: List(Json.Json) = []
  for seg in segs
    if seg.starts_with?(":")
      name = seg.drop_prefix(":") or seg
      out_segs = out_segs.append("{#{name}}")
      params = params.append(
        Json.Object({
          "name": Json.String(name),
          "in": Json.String("path"),
          "required": Json.Boolean(true),
          "schema": Json.Object({"type": Json.String("string")})
        })
      )
    else if seg.starts_with?("*")
      name = seg.drop_prefix("*") or "tail"
      out_segs = out_segs.append("{#{name}}")
      params = params.append(
        Json.Object({
          "name": Json.String(name),
          "in": Json.String("path"),
          "required": Json.Boolean(true),
          "schema": Json.Object({"type": Json.String("string")})
        })
      )
    else
      out_segs = out_segs.append(seg)
    end
  end
  ("/#{out_segs.join("/")}", params)
end

fn openapi_spec[C](router: Router(C), title: Text, version: Text) : Json.Json
  var paths: Map(Text, Json.Json) = {}
  var components: Map(Text, Json.Json) = {}
  for doc in router.docs
    (oa_path, path_params) = openapi_path_and_params(doc.path)
    var op: Map(Text, Json.Json) = {}
    if not doc.summary.empty?
      op = op.set("summary", Json.String(doc.summary))
    end
    if not path_params.empty?
      op = op.set("parameters", Json.Array(path_params))
    end
    if doc.request_schema is Some(req_sch)
      (clean_req, next_c) = extract_schema_defs(req_sch, components)
      components = next_c
      op = op.set(
        "requestBody",
        Json.Object({
          "required": Json.Boolean(true),
          "content": Json.Object({"application/json": Json.Object({"schema": clean_req})})
        })
      )
    end
    status_key = "#{doc.success_status}"
    resp_obj = case doc.response_schema
      Some(res_sch):
        (clean_res, next_c) = extract_schema_defs(res_sch, components)
        components = next_c
        Json.Object({
          "description": Json.String("OK"),
          "content": Json.Object({"application/json": Json.Object({"schema": clean_res})})
        })
      None: Json.Object({"description": Json.String("OK")})
    end
    op = op.set("responses", Json.Object({status_key: resp_obj}))
    method_key = doc.method.ascii_lowercase
    existing_item = case paths.get(oa_path)
      Some(Json.Object(m)): m
      None | Some(_): {}
    end
    paths = paths.set(oa_path, Json.Object(existing_item.set(method_key, Json.Object(op))))
  end
  var root: Map(Text, Json.Json) = {
    "openapi": Json.String("3.1.0"),
    "info": Json.Object({"title": Json.String(title), "version": Json.String(version)}),
    "paths": Json.Object(paths)
  }
  if not components.empty?
    root = root.set("components", Json.Object({"schemas": Json.Object(components)}))
  end
  Json.Object(root)
end

fn escape_html(raw: Text) : Text
  promise "escaped HTML contains no raw angle brackets or quotes"
    not result.contains?("<") and
      not result.contains?(">") and
      not result.contains?("\"") and
      not result.contains?("'")
  end

  raw.replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;").replace("\"", "&quot;")
    .replace("'", "&#39;")
end

fn openapi_docs_html(title: Text) : HttpServer.Response
  safe_title = escape_html(title)
  page = """
    <!doctype html>
    <html lang="en">
    <head>
      <meta charset="utf-8">
      <meta name="viewport" content="width=device-width, initial-scale=1">
      <title>#{safe_title} — OpenAPI</title>
      <style>
        body { font-family: system-ui, sans-serif; max-width: 920px; margin: 2rem auto; padding: 0 1rem; color: #111; }
        pre { background: #f6f8fa; padding: 1rem; border-radius: 8px; overflow-x: auto; }
      </style>
    </head>
    <body>
      <h1>#{safe_title} API</h1>
      <p>OpenAPI 3.1 specification: <a href="/openapi.json"><code>/openapi.json</code></a></p>
      <pre id="spec">Loading /openapi.json...</pre>
      <script>
        fetch('/openapi.json').then(r => r.text()).then(t => { document.getElementById('spec').textContent = t; });
      </script>
    </body>
    </html>
    """
  HttpServer.html(200, page)
end

fn with_openapi[C](router: Router(C), title: Text, version: Text) : Router(C)
  docs_page = openapi_docs_html(title)
  var next = router.get(
    "/docs",
    fn(_ctx, _wctx)
      docs_page
    end
  )
  next.openapi_meta = Some((title, version))
  next
end

fn path_matches_scope?(prefix: Text, norm_path: Text) : Bool
  return true if prefix == "/"
  norm_path == prefix or norm_path.starts_with?("#{prefix}/")
end

fn upgrade_proceed_sentinel() : HttpServer.Response
  HttpServer.response(200, [("x-mo-internal-proceed", "1")], "".bytes)
end

fn check_upgrade_gate[C](
  middlewares: List(fn(C, Context, fn(C, Context) : HttpServer.Response) : HttpServer.Response),
  ctx: C,
  wctx: Context
) : Result(List((Text, Text)), HttpServer.Response)
  res = apply_middlewares_chain(
    middlewares,
    fn(_c, _wc) upgrade_proceed_sentinel() end,
    0,
    ctx,
    wctx
  )
  if res.header("x-mo-internal-proceed") == Some("1")
    extra = res.headers.filter(fn(h) h.0.ascii_lowercase != "x-mo-internal-proceed" end)
    Ok(extra)
  else
    Error(res)
  end
end

fn upgrade_required_response() : HttpServer.Response
  HttpServer.encoded_json_response(426, Json.Object({"error": Json.String("upgrade_required")}))
    .with_header("Upgrade", "websocket")
end

fn dispatch_core[C](router: Router(C), ctx: C, wctx: Context) : HttpServer.Response
  req = wctx.request
  norm_req_path = normalize_path(req.path)
  req_segs = split_normalized_segments(norm_req_path)
  is_head = req.method == "HEAD"
  var allowed: List(Text) = []
  var fallback_get: Option((RouteEntry(C), Map(Text, Text), Text)) = None
  for entry in router.routes
    if match_segments(entry.segments, req_segs) is Some((params, tail))
      if entry.method == req.method
        matched_ctx = Context(request: req, params: params, tail: tail, matched_route: entry.path)
        return entry.handler(ctx, matched_ctx)
      end
      if is_head and entry.method == "GET" and fallback_get is None
        fallback_get = Some((entry, params, tail))
      end
      if not allowed.contains?(entry.method)
        allowed = allowed.append(entry.method)
      end
    end
  end
  if router.openapi_meta is Some((title, version)) and norm_req_path == "/openapi.json"
    if req.method == "GET" or is_head
      spec_bytes = openapi_spec(router, title, version).to_text.bytes
      if is_head
        return HttpServer.response(
          200,
          [
            ("Content-Type", "application/json; charset=utf-8"),
            ("Content-Length", "#{spec_bytes.size}")
          ],
          "".bytes
        )
      end
      return HttpServer.bytes(200, "application/json; charset=utf-8", spec_bytes)
    end
    if not allowed.contains?("GET")
      allowed = allowed.append("GET")
    end
  end
  if fallback_get is Some((entry, params, tail))
    matched_ctx = Context(request: req, params: params, tail: tail, matched_route: entry.path)
    res = entry.handler(ctx, matched_ctx)
    hdrs = case res.header("Content-Length")
      Some(_): res.headers
      None: res.headers.append(("Content-Length", "#{res.body.size}"))
    end
    return HttpServer.response(res.status, hdrs, "".bytes)
  end
  if req.method == "GET" and
    match_ws_route(router.ws_routes, req_segs) is Some((ws_route, params, tail))
    ws_ctx = Context(request: req, params: params, tail: tail, matched_route: ws_route.path)
    return case check_upgrade_gate(ws_route.middlewares, ctx, ws_ctx)
      Error(denied): denied
      Ok(_): upgrade_required_response()
    end
  end
  fallback_res = if not allowed.empty?
    var allow_list = allowed
    if allow_list.contains?("GET") and not allow_list.contains?("HEAD")
      allow_list = allow_list.append("HEAD")
    end
    HttpServer.encoded_json_response(405, Json.Object({"error": Json.String("method_not_allowed")}))
      .with_header("Allow", allow_list.join(", "))
  else
    HttpServer.encoded_json_response(404, Json.Object({"error": Json.String("not_found")}))
  end
  if req.method == "OPTIONS"
    var matching_mws: List(
      fn(C, Context, fn(C, Context) : HttpServer.Response) : HttpServer.Response
    ) =
    []
    for sc in router.scopes
      if path_matches_scope?(sc.prefix, norm_req_path)
        matching_mws = matching_mws.concat(sc.middlewares)
      end
    end
    if not matching_mws.empty?
      return apply_middlewares_chain(matching_mws, fn(_c, _wc) fallback_res end, 0, ctx, wctx)
    end
  end
  fallback_res
end

fn handle[C](router: Router(C), ctx: C, req: HttpServer.Request) : HttpServer.Response
  base_ctx = Context(request: req, params: {}, tail: "", matched_route: "")
  apply_middlewares_chain(
    router.middlewares,
    fn(c, wc)
      dispatch_core(router, c, wc)
    end,
    0,
    ctx,
    base_ctx
  )
end

fn ignore_http_res[T, E](res: Result(T, E)) : Unit
  case res
    Ok(_): Unit
    Error(_): Unit
  end
end

fn match_ws_route[C](routes: List(WsRoute(C)), req_segs: List(Text)) : Option(
  (WsRoute(C), Map(Text, Text), Text)
)
  for entry in routes
    if match_segments(entry.segments, req_segs) is Some((params, tail))
      return Some((entry, params, tail))
    end
  end
  None
end

fn match_sse_route[C](routes: List(SseRoute(C)), req_segs: List(Text)) : Option(
  (SseRoute(C), Map(Text, Text), Text)
)
  for entry in routes
    if match_segments(entry.segments, req_segs) is Some((params, tail))
      return Some((entry, params, tail))
    end
  end
  None
end

fn serve_exchange[C](router: Router(C), ctx: C, exchange: HttpServer.Exchange) : Unit
  while true
    case HttpServer.request(exchange)
      Error(HttpServer.ConnectionClosed): return Unit
      Error(HttpServer.TimedOut): return Unit
      Error(HttpServer.BodyTooLarge(limit: _)):
        ignore_http_res(
          HttpServer.respond(
            exchange,
            HttpServer.encoded_json_response(
              413,
              Json.Object({"error": Json.String("payload_too_large")})
            )
          )
        )
        return Unit
      Error(HttpServer.ProtocolError(reason: _)):
        ignore_http_res(
          HttpServer.respond(
            exchange,
            HttpServer.encoded_json_response(
              400,
              Json.Object({"error": Json.String("bad_request")})
            )
          )
        )
        return Unit
      Error(_): return Unit
      Ok(req):
        if req.method == "GET" and (not router.ws_routes.empty? or not router.sse_routes.empty?)
          req_segs = split_segments(req.path)
          if match_ws_route(router.ws_routes, req_segs) is Some((ws_route, params, tail))
            wctx = Context(request: req, params: params, tail: tail, matched_route: ws_route.path)
            all_mws = router.middlewares.concat(ws_route.middlewares)
            case check_upgrade_gate(all_mws, ctx, wctx)
              Error(denied_res): ignore_http_res(HttpServer.respond(exchange, denied_res))
              Ok(_extra_headers):
                case exchange.upgrade_ws
                  Ok(sock): ws_route.handler(ctx, wctx, sock)
                  Error(HttpServer.ProtocolError(reason: _)): ignore_http_res(
                    HttpServer.respond(exchange, upgrade_required_response())
                  )
                  Error(_): Unit
                end
            end
            return Unit
          end
          if match_sse_route(router.sse_routes, req_segs) is Some((sse_route, params, tail))
            wctx = Context(request: req, params: params, tail: tail, matched_route: sse_route.path)
            all_mws = router.middlewares.concat(sse_route.middlewares)
            case check_upgrade_gate(all_mws, ctx, wctx)
              Error(denied_res): ignore_http_res(HttpServer.respond(exchange, denied_res))
              Ok(extra_headers):
                case exchange.start_sse(extra_headers)
                  Ok(stream): sse_route.handler(ctx, wctx, stream)
                  Error(_): Unit
                end
            end
            return Unit
          end
        end
        res = handle(router, ctx, req)
        case HttpServer.respond(exchange, res)
          Ok(_): Unit
          Error(_): return Unit
        end
    end
  end
end

fn serve[C](router: Router(C), ctx: C, listener: HttpServer.Listener, processes: Processes) : Result(
  Unit,
  HttpServer.ServerError
)
  HttpServer.serve(
    listener,
    processes,
    fn(ex)
      serve_exchange(router, ctx, ex)
    end
  )
end

fn start[C](
  router: Router(C),
  ctx: C,
  http: HttpServer,
  processes: Processes,
  cfg: HttpServer.Config
) : Result((Int, Pid(HttpServer.ServerCmd)), HttpServer.ServerError)
  HttpServer.start(
    http,
    processes,
    cfg,
    fn(ex)
      serve_exchange(router, ctx, ex)
    end
  )
end

struct DemoUser
  id: Int
  name: Text
  parent: Option(DemoNode)
end

enum DemoNode
  Leaf(Int)
  Branch(left: DemoNode, right: DemoNode)
end

struct CreateUserIn
  name: Text
  tree: DemoNode
end

enum DemoErr
  DemoMissing(id: Int)
  EmptyName
end

struct DemoApp
  files: ReadFiles
end

fn map_demo_err(err: DemoErr) : HttpServer.Response
  case err
    DemoMissing(id: _): domain_error(404, err)
    EmptyName: domain_error(422, err)
  end
end

test "Web.Router handles params, scope, CORS, static ETag/304, exhaustive errors, and OpenAPI 3.1"
  files = Files.in_memory({
    "public/app-a1b2c3d4.js": "console.log('mo');",
    "public/notes.txt": "hello"
  }).read_only
  app = DemoApp(files: files)
  api_sub = new[DemoApp]().get_json[DemoApp, DemoUser, DemoErr](
    "/users/:id",
    "Fetch user",
    fn(_app, wctx)
      id = case path_int(wctx, "id")
        Ok(v): v
        Error(_): return Error(DemoMissing(id: -1))
      end
      return Error(DemoMissing(id: id)) if id <= 0
      Ok(DemoUser(id: id, name: "ada", parent: Some(Leaf(id))))
    end,
    map_demo_err
  ).post_json_status[DemoApp, CreateUserIn, DemoUser, DemoErr](
    "/users",
    "Create user",
    201,
    fn(_app, _wctx, input)
      return Error(EmptyName) if input.name.trim.empty?
      Ok(DemoUser(id: 7, name: input.name, parent: Some(input.tree)))
    end,
    map_demo_err
  )
  router = new[DemoApp]().wrap(cors("https://mo.dev")).scope("/api", api_sub).static_dir(
    "/assets",
    "public",
    fn(a) a.files end
  ).with_openapi("Demo", "1.0.0")

  ok_res = handle(router, app, HttpServer.get("/api/users/42"))
  assert ok_res.status == 200
  assert ok_res.header("Access-Control-Allow-Origin") == Some("https://mo.dev")
  assert ok_res.body_json[DemoUser] == Ok(DemoUser(id: 42, name: "ada", parent: Some(Leaf(42))))

  miss_res = handle(router, app, HttpServer.get("/api/users/0"))
  assert miss_res.status == 404

  created = handle(
    router,
    app,
    HttpServer.post("/api/users").with_json(
      CreateUserIn(name: "grace", tree: Branch(left: Leaf(1), right: Leaf(2)))
    )
  )
  assert created.status == 201
  assert created.body_json[DemoUser] ==
    Ok(DemoUser(id: 7, name: "grace", parent: Some(Branch(left: Leaf(1), right: Leaf(2)))))

  bad_json = handle(router, app, HttpServer.post("/api/users").with_text("{bad"))
  assert bad_json.status == 400

  mna = handle(router, app, HttpServer.delete("/api/users/42"))
  assert mna.status == 405
  assert mna.header("Allow") == Some("GET, HEAD")

  preflight = handle(router, app, HttpServer.make_request("OPTIONS", "/api/users"))
  assert preflight.status == 204
  assert preflight.header("Access-Control-Allow-Origin") == Some("https://mo.dev")

  asset = handle(router, app, HttpServer.get("/assets/app-a1b2c3d4.js"))
  assert asset.status == 200
  assert asset.header("Cache-Control") == Some("public, max-age=31536000, immutable")
  assert asset.header("X-Content-Type-Options") == Some("nosniff")
  etag = asset.header("ETag") or stop "etag"
  not_mod = handle(
    router,
    app,
    HttpServer.get("/assets/app-a1b2c3d4.js").with_header("If-None-Match", etag)
  )
  assert not_mod.status == 304 and not_mod.body.size == 0

  trav = handle(router, app, HttpServer.get("/assets/../secret.txt"))
  assert trav.status == 404

  oa_res = handle(router, app, HttpServer.get("/openapi.json"))
  assert oa_res.status == 200
  oa_doc = Json.parse(oa_res.body_text or "") or stop "oa"
  assert oa_doc.text_at("openapi") == Some("3.1.0")
  assert oa_doc.get("paths").and_then(fn(p) p.get("/api/users/{id}") end).and_then(
    fn(p) p.get("get") end
  ).and_then(fn(p) p.get("summary") end) ==
    Some(Json.String("Fetch user"))
  assert oa_doc.path("components.schemas") is Some(Json.Object(schemas)) and not schemas.empty?

  docs_res = handle(router, app, HttpServer.get("/docs"))
  assert docs_res.status == 200
  assert (docs_res.body_text or "").contains?("/openapi.json")

  head_res = handle(router, app, HttpServer.make_request("HEAD", "/api/users/42"))
  assert head_res.status == 200 and head_res.body.size == 0
  assert (head_res.header("Content-Length") or "0") != "0"

  scoped_cors_router = new[DemoApp]().with_openapi("Title <script>alert(1)</script>", "1.0.0").scope(
    "/scoped",
    new[DemoApp]().wrap(cors("https://scoped.dev")).get_json[DemoApp, DemoUser, DemoErr](
      "/item",
      "Post-OpenAPI route",
      fn(_a, _w) Ok(DemoUser(id: 1, name: "post", parent: None)) end,
      map_demo_err
    )
  )
  scoped_opt = handle(scoped_cors_router, app, HttpServer.make_request("OPTIONS", "/scoped/item"))
  assert scoped_opt.status == 204
  assert scoped_opt.header("Access-Control-Allow-Origin") == Some("https://scoped.dev")

  xss_docs = handle(scoped_cors_router, app, HttpServer.get("/docs"))
  assert not (xss_docs.body_text or "").contains?("<script>alert(1)</script>")
  assert (xss_docs.body_text or "").contains?("&lt;script&gt;alert(1)&lt;/script&gt;")

  late_oa = handle(scoped_cors_router, app, HttpServer.get("/openapi.json"))
  assert (late_oa.body_text or "").contains?("/scoped/item")
end

test "Web.Router serves SSE and WebSocket via HttpServer.fake under sim"
  procs = Processes.simulated(99)
  http = HttpServer.fake()
  files = Files.in_memory({}).read_only
  app = DemoApp(files: files)

  router = new[DemoApp]().sse(
    "/events",
    fn(_a, _wctx, stream)
      ignore_http_res(
        HttpServer.send(
          stream,
          HttpServer.SseEvent(event: Some("tick"), id: Some("1"), data: "hello")
        )
      )
      stream.close
    end
  ).ws(
    "/chat",
    fn(_a, _wctx, sock)
      case sock.receive(1.second)
        Ok(HttpServer.WsText(msg)): ignore_http_res(sock.send_text("echo:#{msg}"))
        Ok(_) | Error(_): Unit
      end
      ignore_http_res(sock.close(1000, "done"))
    end
  )

  (port, srv) = start(router, app, http, procs, HttpServer.config("127.0.0.1", 8081)) or
    stop "start"
  (sse_status, _, sse_reader) = http.open_fake(port, "GET", "/events", [], [], "".bytes, 2.seconds) or
    stop "sse"
  assert sse_status == 200
  sse_body = HttpServer.read_all_chunks(sse_reader, 2.seconds) or stop "sse body"
  assert (sse_body.decode_utf8 or "").contains?("event: tick\nid: 1\ndata: hello\n\n")

  client_ws = http.open_fake_ws(port, "GET", "/chat", [], [], "".bytes, 2.seconds) or stop "ws"
  assert client_ws.send_text("ping") == Ok(Unit)
  assert client_ws.receive(2.seconds) == Ok(HttpServer.WsText("echo:ping"))
  assert client_ws.close(1000, "bye") == Ok(Unit)

  assert HttpServer.shutdown(procs, srv, 2.seconds)

  gated_sub = new[DemoApp]().wrap(fn(a, wctx, next)
    if wctx.request.bearer_token != Some("secret-tok")
      return HttpServer.text(401, "unauthorized")
    end
    next(a, wctx)
  end).sse(
    "/feed",
    fn(_a, _wctx, stream)
      ignore_http_res(
        HttpServer.send(stream, HttpServer.SseEvent(event: None, id: None, data: "ok"))
      )
      stream.close
    end
  ).ws(
    "/live",
    fn(_a, _wctx, sock)
      ignore_http_res(sock.send_text("granted"))
      ignore_http_res(sock.close(1000, "ok"))
    end
  )
  gated_router = new[DemoApp]().scope("/priv", gated_sub)
  (gport, gsrv) = start(gated_router, app, http, procs, HttpServer.config("127.0.0.1", 8082)) or
    stop "gstart"

  (unauth_sse_st, _, _) = http.open_fake(gport, "GET", "/priv/feed", [], [], "".bytes, 2.seconds) or
    stop "unauth_sse"
  assert unauth_sse_st == 401

  (auth_sse_st, _, _) = http.open_fake(
    gport,
    "GET",
    "/priv/feed",
    [],
    [("Authorization", "Bearer secret-tok")],
    "".bytes,
    2.seconds
  ) or
    stop "auth_sse"
  assert auth_sse_st == 200

  assert http.open_fake_ws(gport, "GET", "/priv/live", [], [], "".bytes, 2.seconds) is Error(_)

  plain_ws_res = handle(gated_router, app, HttpServer.get("/priv/live").with_bearer("secret-tok"))
  assert plain_ws_res.status == 426

  authed_ws = http.open_fake_ws(
    gport,
    "GET",
    "/priv/live",
    [],
    [("Authorization", "Bearer secret-tok")],
    "".bytes,
    2.seconds
  ) or
    stop "authed_ws"
  assert authed_ws.receive(2.seconds) == Ok(HttpServer.WsText("granted"))
  assert HttpServer.shutdown(procs, gsrv, 2.seconds)
end

fn route_match_round_trip(raw_id: Text, raw_tail: Text) : Bool
  promise "pre-split route matching round-trips percent-encoded params and wildcards"
    result
  end

  enc_id = Url.percent_encode(raw_id)
  enc_tail = Url.percent_encode(raw_tail)
  return true if enc_id.empty? or enc_tail.empty?
  segs = compile_segments("/items/:id/*rest")
  req_segs = split_segments("/items/#{enc_id}/#{enc_tail}")
  case match_segments(segs, req_segs)
    Some((params, tail)): params.get("id") == Some(raw_id) and
      params.get("rest") == Some(raw_tail) and
      tail == raw_tail
    None: false
  end
end

fn rejects_traversal_subpaths(a: Text, b: Text) : Bool
  promise "valid_static_subpath? always rejects constructed traversal, backslash, NUL, and rooted paths"
    result
  end

  not valid_static_subpath?("../#{a}") and
    not valid_static_subpath?("#{a}/../#{b}") and
    not valid_static_subpath?("#{a}\\#{b}") and
    not valid_static_subpath?("#{a}\u{0}#{b}") and
    not valid_static_subpath?("/#{a}")
end
