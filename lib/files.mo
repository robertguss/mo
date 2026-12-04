module Files
expose walk, FileStat(..), stat, copy

## Every entry below folder, each named by its path from folder: a folder's entries in list's
## order, each folder followed by what's inside it. It doesn't enter links, and stops at the
## first folder it can't read. It is ReadFiles.walk, on this capability read-only.
fn walk(files: Files, folder: Text) : Result(List(Entry), FileError)
  examples
    Files.in_memory({"b.txt": "", "a/c.txt": "", "a/d/e.txt": ""}).walk(".") ==
      Ok([
        Entry(name: "a", kind: Folder),
        Entry(name: "a/c.txt", kind: File),
        Entry(name: "a/d", kind: Folder),
        Entry(name: "a/d/e.txt", kind: File),
        Entry(name: "b.txt", kind: File)
      ])
    Files.in_memory({"a/b/c.txt": ""}).walk("a") ==
      Ok([Entry(name: "b", kind: Folder), Entry(name: "b/c.txt", kind: File)])
    Files.in_memory({}).walk(".") == Ok([])
    Files.in_memory({}).walk("gone") == Error(NotFound(path: "gone"))
  end

  files.read_only.walk(folder)
end

struct FileStat
  kind: Text
  size: Int
  mtime: Time
end

fn stat(files: Files, path: Text) : Result(FileStat, FileError)
  files.stat_raw(path).map(stat_value)
end

fn stat_value(raw: (Text, Int, Time)) : FileStat
  FileStat(kind: raw.0, size: raw.1, mtime: raw.2)
end

fn copy(files: Files, from: Text, to: Text) : Result(Unit, FileError)
  input = try files.read_only.open(from)
  scratch = try files.temp_folder("mo-copy")
  temporary = "#{scratch}/bytes"
  result = copy_to(files, input, temporary, to)
  cleanup = files.remove_all(scratch)
  case result
    Ok(_): cleanup
    Error(problem): Error(problem)
  end
end

fn copy_to(files: Files, input: Files.File, scratch: Text, target: Text) : Result(Unit, FileError)
  output = try files.open(scratch)
  var offset = 0
  while true
    bytes = try input.read_at(offset, 65536)
    break if bytes.empty?
    try output.write_at(offset, bytes)
    offset += bytes.size
  end
  files.rename(scratch, target)
end

test "file metadata and chunked copy work on binary data"
  data = Bytes.zeroed(128000).push(b'\xFF')
  files = Files.in_memory_bytes({"sandbox/input": data, "keep": "no".bytes})
  cap = files.within("sandbox")
  assert cap.stat("input") is Ok(info)
  assert info.kind == "file" and info.size == 128001
  assert info.mtime.unix_micros == 0
  assert cap.copy("input", "copy") == Ok(Unit)
  assert cap.read_only.read_bytes("copy") == Ok(data)
  assert cap.copy("copy", "copy") == Ok(Unit)
  assert cap.read_bytes("copy") == Ok(data)
  assert cap.copy("copy", "../keep").error?
  assert files.read_bytes("keep") == Ok("no".bytes)
  assert cap.temp_folder("work") is Ok(work)
  assert files.exists?("sandbox/#{work}")
  assert not files.exists?(work)
  assert cap.remove_folder(work) == Ok(Unit)
end
