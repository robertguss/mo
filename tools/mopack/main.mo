module Main
use Command
use Pack

fn usage() : Text
  "usage: mopack pack [DIR] [OUT_PREFIX] | mopack verify [OUT_PREFIX]"
end

fn main(args: Args, console: Console, files: Files, cmd: Command, procs: Processes) : Int
  list = args.list
  case list.first
    Some("pack"):
      target = list.get(1) or "."
      prefix = list.get(2) or "bundle"
      case Pack.pack_folder(procs, files.read_only, files, cmd, target, prefix)
        Ok(m):
          console.print(
            "packed #{m.entries.size} files (#{m.algorithm}) sha256=#{m.archive_sha256}"
          )
          0
        Error(e):
          console.error("mopack pack failed: #{e}")
          1
      end
    Some("verify"):
      prefix = list.get(1) or "bundle"
      case Pack.verify_bundle(files.read_only, prefix)
        Ok(m):
          console.print("verified #{m.entries.size} files (#{m.algorithm}) ok")
          0
        Error(e):
          console.error("mopack verify failed: #{e}")
          1
      end
    Some("--help") | Some("-h"):
      console.print(usage())
      0
    else:
      console.error(usage())
      2
  end
end

fn fixture_files() : List((Text, Bytes))
  var out: List((Text, Bytes)) = []
  chunk = "mo-living-software-benchmark-payload-0123456789abcdef\n".repeat(32).bytes
  for i in 0..24
    out = out.append(("dir/file-#{i}.txt", chunk))
  end
  out
end

fn bench_pack_zstd() : Int
  cfg = Pack.PackConfig(name: "bench", algorithm: "zstd", workers: 1, exclude: [])
  case Pack.pack_entries_serial(cfg, fixture_files(), None, "bench-key")
    Ok(p): p.archive.size
    Error(_): -1
  end
end

fn bench_pack_gzip() : Int
  cfg = Pack.PackConfig(name: "bench", algorithm: "gzip", workers: 1, exclude: [])
  case Pack.pack_entries_serial(cfg, fixture_files(), None, "bench-key")
    Ok(p): p.archive.size
    Error(_): -1
  end
end

test "mopack CLI pack and verify end-to-end with in-memory files"
  files = Files.in_memory({"a.txt": "hello", "sub/b.txt": "world"})
  cmd = Command.fake({})
  procs = Processes.simulated(5)
  assert Pack.pack_folder(procs, files.read_only, files, cmd, ".", "out") is Ok(m)
  assert m.entries.size == 2
  assert Pack.verify_bundle(files.read_only, "out") == Ok(m)
end
