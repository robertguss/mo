module Main
use HttpServer
use Web

enum StoreError
  Io(Text)
end

struct App
  files: Files
end

fn store_error_response(err: StoreError) : HttpServer.Response
  case err
    Io(_): Web.domain_error(500, err)
  end
end

fn build_router() : Web.Router(App)
  Web.new[App]().post(
    "/write",
    fn(app, _wctx) Web.json_result(post_write(app.files), 200, store_error_response) end
  ).get(
    "/read",
    fn(app, _wctx) Web.json_result(get_read(app.files.read_only), 200, store_error_response) end
  )
end

fn map_io(res: Result(T, FileError)) : Result(T, StoreError)
  res.map_error(fn(e) Io(e.to_text) end)
end

fn post_write(files: Files) : Result(Text, StoreError)
  fh = try map_io(files.open("store.bin"))
  try map_io(fh.lock_exclusive)
  try map_io(fh.write_at(0, "hello-lock".bytes))
  try map_io(fh.sync)
  try map_io(fh.unlock)
  Ok("written")
end

fn get_read(files: ReadFiles) : Result(Text, StoreError)
  fh = try map_io(files.open("store.bin"))
  try map_io(fh.lock_shared)
  n = try map_io(fh.size)
  raw = try map_io(fh.read_at(0, n))
  try map_io(fh.unlock)
  Ok(raw.decode_utf8 or "bad")
end

fn hold_exclusive_and_drop(files: Files, path: Text) : Result(Unit, FileError)
  fh = try files.open(path)
  try fh.lock_exclusive
  Ok(Unit)
end

test "advisory file locks upgrade downgrade conflict and auto-release on drop"
  files = Files.in_memory({"a.bin": "seed"})
  assert files.open("a.bin") is Ok(h1)
  assert files.open("a.bin") is Ok(h2)
  assert h1.unlock == Ok(Unit)
  assert h1.lock_shared == Ok(Unit)
  assert h2.lock_shared == Ok(Unit)
  assert h1.lock_exclusive == Error(FileError.Failed(path: "a.bin", reason: "file is locked"))
  assert h2.unlock == Ok(Unit)
  assert h1.lock_exclusive == Ok(Unit)
  assert h1.lock_exclusive == Ok(Unit)
  assert h2.lock_shared ==
    Error(FileError.Failed(path: "a.bin", reason: "file is locked exclusively"))
  assert h2.lock_exclusive == Error(FileError.Failed(path: "a.bin", reason: "file is locked"))
  assert h1.lock_shared == Ok(Unit)
  assert h2.lock_shared == Ok(Unit)
  assert h1.unlock == Ok(Unit)
  assert h2.unlock == Ok(Unit)
  assert hold_exclusive_and_drop(files, "b.bin") == Ok(Unit)
  assert files.open("b.bin") is Ok(h3)
  assert h3.lock_exclusive == Ok(Unit)
  assert h3.unlock == Ok(Unit)
end

test "ReadFiles.open enforces confinement and read-only attenuation"
  files = Files.in_memory({"dir/data.bin": "012345"})
  ro = files.read_only
  assert ro.open("missing.bin") is Error(FileError.NotFound(path: "missing.bin"))
  assert not ro.exists?("missing.bin")
  assert ro.open("../escape.bin") is Error(FileError.NotAllowed(path: "../escape.bin"))
  assert ro.open("dir") is Error(FileError.Failed(path: "dir", reason: "is a folder"))
  assert ro.open("dir/data.bin") is Ok(fh)
  assert fh.size == Ok(6)
  assert fh.read_at(1, 3) == Ok("123".bytes)
  assert fh.lock_shared == Ok(Unit)
  assert fh.unlock == Ok(Unit)
  assert fh.write_at(0, "x".bytes) == Error(FileError.NotAllowed(path: "dir/data.bin"))
  assert fh.truncate(2) == Error(FileError.NotAllowed(path: "dir/data.bin"))
  assert fh.sync == Error(FileError.NotAllowed(path: "dir/data.bin"))
  assert fh.lock_exclusive == Error(FileError.NotAllowed(path: "dir/data.bin"))
  assert files.read_text("dir/data.bin") == Ok("012345")
end

test "Web.handle passes read_only attenuation from Files for read routes"
  files = Files.in_memory({})
  router = build_router()
  app = App(files: files)
  assert Web.handle(router, app, HttpServer.post("/write")).body_text == Some("\"written\"")
  assert Web.handle(router, app, HttpServer.get("/read")).body_text == Some("\"hello-lock\"")
end
