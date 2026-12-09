module PackTest
use Command
use Pack

test "black-box pack_folder and verify_bundle succeed with fake Files, Command, and Processes"
  src = Files.in_memory({
    "mopack.toml": "name = \"sample\"\nalgorithm = \"zstd\"\nworkers = 4\nexclude = [\".git/\", \"ignored/\"]\n",
    "src/app.mo": "module App\n",
    "README.md": "# Sample\n",
    "ignored/secret.txt": "skip-me"
  })
  cmd = Command.fake(
    Command.replies([
      (
        Command.spec("git", ["rev-parse", "--short=12", "HEAD"]).in_folder("."),
        Command.ok_output("53c4dc36abcd\n")
      )
    ])
  )
  procs = Processes.simulated(42)
  manifest = case Pack.pack_folder(procs, src.read_only, src, cmd, ".", "release")
    Ok(m): m
    Error(e): stop "pack_folder failed: #{e}"
  end
  assert manifest.name == "sample"
  assert manifest.algorithm == "zstd"
  assert manifest.git_rev == Some("53c4dc36abcd")
  assert manifest.entries.size == 3
  assert not manifest.entries.any?(fn(e) e.path.starts_with?("ignored/") end)

  verified = case Pack.verify_bundle(src.read_only, "release")
    Ok(m): m
    Error(e): stop "verify_bundle failed: #{e}"
  end
  assert verified == manifest
end

test "black-box verify_entries rejects archive tamper and HMAC tamper"
  procs = Processes.simulated(9)
  cfg = Pack.PackConfig(name: "tamper", algorithm: "gzip", workers: 2, exclude: [])
  packed = case Pack.pack_entries(
    procs,
    cfg,
    [("a.txt", "alpha".bytes), ("b/c.txt", "beta-gamma".bytes)],
    None,
    "test-key"
  )
    Ok(p): p
    Error(e): stop "pack_entries failed: #{e}"
  end
  assert Pack.verify_entries(packed.manifest, packed.archive, "test-key") ==
    Ok([("a.txt", "alpha".bytes), ("b/c.txt", "beta-gamma".bytes)])
  assert Pack.verify_entries(packed.manifest, packed.archive.concat("!".bytes), "test-key") is
    Error(Pack.ArchiveTampered(expected: _, actual: _))
  assert Pack.verify_entries(packed.manifest, packed.archive, "wrong-key") ==
    Error(Pack.HmacMismatch)
end

test "black-box parse_config validates TOML fields and rejects bad algorithms"
  assert Pack.parse_config("name = \"ok\"\nalgorithm = \"gzip\"\nworkers = 4\nexclude = []\n") is
    Ok(_)
  assert Pack.parse_config("name = \"\"\nalgorithm = \"zstd\"\nworkers = 2\nexclude = []\n") is
    Error(Pack.BadConfig(reason: _))
  assert Pack.parse_config("name = \"ok\"\nalgorithm = \"brotli\"\nworkers = 2\nexclude = []\n") ==
    Error(Pack.BadAlgorithm(name: "brotli"))
  assert Pack.parse_config("name = \"ok\"\nalgorithm = \"zstd\"\nworkers = 99\nexclude = []\n") is
    Error(Pack.BadConfig(reason: _))
end
