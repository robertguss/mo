module ReadFiles
expose walk, stat

fn walk(files: ReadFiles, folder: Text) : Result(List(Entry), FileError)
  examples
    Files.in_memory({"b.txt": "", "a/c.txt": "", "a/d/e.txt": ""}).read_only.walk(".") ==
      Ok([
        Entry(name: "a", kind: EntryKind.Folder),
        Entry(name: "a/c.txt", kind: EntryKind.File),
        Entry(name: "a/d", kind: EntryKind.Folder),
        Entry(name: "a/d/e.txt", kind: EntryKind.File),
        Entry(name: "b.txt", kind: EntryKind.File)
      ])
    Files.in_memory({"a/b/c.txt": ""}).read_only.walk("a") ==
      Ok([Entry(name: "b", kind: EntryKind.Folder), Entry(name: "b/c.txt", kind: EntryKind.File)])
    Files.in_memory({}).read_only.walk(".") == Ok([])
    Files.in_memory({}).read_only.walk("gone") == Error(FileError.NotFound(path: "gone"))
  end

  walk_below(files, folder, "")
end

fn walk_below(files: ReadFiles, folder: Text, prefix: Text) : Result(List(Entry), FileError)
  var found = []
  for entry in try files.entries(below(folder, prefix))
    name = below(prefix, entry.name)
    found = found.append(Entry(name: name, kind: entry.kind))
    case entry.kind
      EntryKind.Folder: found = found.concat(try walk_below(files, folder, name))
      EntryKind.File: Unit
      EntryKind.Link: Unit
      EntryKind.Other: Unit
    end
  end
  Ok(found)
end

fn below(folder: Text, name: Text) : Text
  if name == ""
    folder
  else if folder == "" or folder == "."
    name
  else
    "#{folder}/#{name}"
  end
end
