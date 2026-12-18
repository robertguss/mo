module Pack
expose PackConfig(..),
PackEntry(..),
Manifest(..),
PackOutput(..),
PackError(..),
default_config,
parse_config,
hash_entries_parallel,
pack_entries_serial,
pack_entries,
verify_entries,
read_git_head,
pack_folder,
verify_bundle
use Command
use Compress
use Crypto
use Json
use Process
use Toml

max_archive_bytes = 16777216
default_hmac_key = "mopack-integrity-v1"

struct PackConfig
  name: Text
  algorithm: Text
  workers: Int
  exclude: List(Text)
end

struct PackEntry
  path: Text
  size: Int
  sha256: Text
end

struct Manifest
  name: Text
  algorithm: Text
  git_rev: Option(Text)
  entries: List(PackEntry)
  archive_sha256: Text
  hmac_sha256: Text
end

struct PackOutput
  manifest: Manifest
  archive: Bytes
end

enum PackError
  BadConfig(reason: Text)
  BadAlgorithm(name: Text)
  Io(FileError)
  Compression(Compress.CompressError)
  ManifestDecode(Json.JsonDecodeError)
  ProcessFailed(reason: Text)
  ArchiveTampered(expected: Text, actual: Text)
  HmacMismatch
  EntryCountMismatch(expected: Int, actual: Int)
  EntryMismatch(path: Text)
end

struct HashTask
  index: Int
  path: Text
  data: Bytes
end

struct HashDone
  index: Int
  entry: PackEntry
end

fn default_config() : PackConfig
  PackConfig(name: "bundle", algorithm: "zstd", workers: 4, exclude: [".git/", "target/", "build/"])
end

fn valid_algorithm?(alg: Text) : Bool
  examples
    valid_algorithm?("zstd")
    valid_algorithm?("gzip")
    not valid_algorithm?("lz4")
  end

  alg == "zstd" or alg == "gzip"
end

fn parse_config(toml_text: Text) : Result(PackConfig, PackError)
  examples
    parse_config("name = \"demo\"\nalgorithm = \"zstd\"\nworkers = 2\nexclude = [\".git/\"]\n") ==
      Ok(PackConfig(name: "demo", algorithm: "zstd", workers: 2, exclude: [".git/"]))
    parse_config("name = \"demo\"\nalgorithm = \"rar\"\nworkers = 2\nexclude = []\n") ==
      Error(BadAlgorithm(name: "rar"))
  end

  cfg = case Toml.decode[PackConfig](toml_text)
    Ok(c): c
    Error(e): return Error(BadConfig(reason: "#{e}"))
  end
  return Error(BadConfig(reason: "name must not be empty")) if cfg.name.trim.empty?
  return Error(BadAlgorithm(name: cfg.algorithm)) if not valid_algorithm?(cfg.algorithm)
  return Error(BadConfig(reason: "workers must be 1..64")) if cfg.workers < 1 or cfg.workers > 64
  Ok(cfg)
end

fn excluded?(rel: Text, prefixes: List(Text)) : Bool
  examples
    excluded?(".git/HEAD", [".git/", "target/"])
    excluded?("target/release/mo", [".git/", "target/"])
    not excluded?("crates/mo-vm/src/lib.rs", [".git/", "target/"])
  end

  prefixes.any?(fn(p) not p.empty? and (rel == p or rel.starts_with?(p)) end)
end

fn canonical_path(raw: Text) : Text
  promise "canonical_path is idempotent and trims surrounding whitespace"
    result == result.trim and not result.starts_with?("./")
  end

  var cur = raw.trim
  while cur.starts_with?("./")
    cur = (cur.drop_prefix("./") or cur).trim
  end
  cur
end

fn compute_hmac(key: Text, archive_sha: Text, entries: List(PackEntry)) : Text
  lines = entries.map(fn(e) "#{e.path}:#{e.size}:#{e.sha256}" end).join("\n")
  payload = "#{archive_sha}\n#{lines}".bytes
  Crypto.hmac_sha256(key.bytes, payload).to_hex
end

fn hash_worker_loop(inbox: Mailbox(Option(HashTask)), reply: Pid(HashDone)) : Unit
  var running = true
  while running
    case inbox.receive(10.seconds)
      Ok(Some(task)):
        digest = Crypto.sha256(task.data).to_hex
        done = HashDone(
          index: task.index,
          entry: PackEntry(path: task.path, size: task.data.size, sha256: digest)
        )
        case reply.send(done)
          Ok(_): Unit
          Error(_): running = false
        end
      Ok(None) | Error(_): running = false
    end
  end
  inbox.close
end

fn hash_entries_parallel(procs: Processes, files: List((Text, Bytes)), worker_count: Int) : Result(
  List(PackEntry),
  PackError
)
  return Ok([]) if files.empty?
  count = if worker_count < 1: 1 else if worker_count > 16: 16 else: worker_count
  actual_workers = if count > files.size: files.size else: count
  if actual_workers <= 1
    return Ok(
      files.map(fn(item)
        PackEntry(path: item.0, size: item.1.size, sha256: Crypto.sha256(item.1).to_hex)
      end)
    )
  end
  (done_pid, done_box) = case Processes.open_mailbox[HashDone](procs, files.size + 4)
    Ok(pair): pair
    Error(e): return Error(ProcessFailed(reason: "#{e}"))
  end
  var workers: List(Pid(Option(HashTask))) = []
  for _w in 0..actual_workers
    pid = case Process.spawn[Option(HashTask)](procs, fn(mb) hash_worker_loop(mb, done_pid) end)
      Ok(p): p
      Error(e):
        done_box.close
        return Error(ProcessFailed(reason: "#{e}"))
    end
    workers = workers.append(pid)
  end
  var idx = 0
  for item in files
    w_pid = workers.get(idx % actual_workers) or return Error(ProcessFailed(reason: "worker index"))
    case w_pid.send_wait(Some(HashTask(index: idx, path: item.0, data: item.1)), 10.seconds)
      Ok(_): Unit
      Error(e):
        done_box.close
        return Error(ProcessFailed(reason: "#{e}"))
    end
    idx += 1
  end
  for w_pid in workers
    case w_pid.send_wait(None, 5.seconds)
      Ok(_): Unit
      Error(_): Unit
    end
  end
  var results: List(HashDone) = []
  for _i in 0..files.size
    case done_box.receive(15.seconds)
      Ok(item): results = results.append(item)
      Error(e):
        done_box.close
        return Error(ProcessFailed(reason: "#{e}"))
    end
  end
  done_box.close
  ordered = results.sort_by(fn(r) r.index end)
  Ok(ordered.map(fn(r) r.entry end))
end

fn compress_payload(algorithm: Text, tar_bytes: Bytes) : Result(Bytes, PackError)
  case algorithm
    "zstd": Compress.zstd_compress(tar_bytes).map_error(fn(e) Compression(e) end)
    "gzip": Compress.gzip(tar_bytes).map_error(fn(e) Compression(e) end)
    else: Error(BadAlgorithm(name: algorithm))
  end
end

fn decompress_payload(algorithm: Text, payload: Bytes) : Result(Bytes, PackError)
  case algorithm
    "zstd": Compress.zstd_decompress(payload, max_archive_bytes).map_error(fn(e) Compression(e) end)
    "gzip": Compress.gunzip(payload, max_archive_bytes).map_error(fn(e) Compression(e) end)
    else: Error(BadAlgorithm(name: algorithm))
  end
end

fn pack_with_hashed(
  cfg: PackConfig,
  sorted: List((Text, Bytes)),
  entries: List(PackEntry),
  git_rev: Option(Text),
  hmac_key: Text
) : Result(PackOutput, PackError)
  tar_items = sorted.map(fn(item)
    Compress.TarEntry(path: item.0, kind: Compress.Regular, data: item.1, mode: 420, mtime: 0)
  end)
  tar_bytes = try Compress.tar_pack(tar_items).map_error(fn(e) Compression(e) end)
  archive = try compress_payload(cfg.algorithm, tar_bytes)
  archive_sha = Crypto.sha256(archive).to_hex
  mac = compute_hmac(hmac_key, archive_sha, entries)
  manifest = Manifest(
    name: cfg.name,
    algorithm: cfg.algorithm,
    git_rev: git_rev,
    entries: entries,
    archive_sha256: archive_sha,
    hmac_sha256: mac
  )
  Ok(PackOutput(manifest: manifest, archive: archive))
end

fn pack_entries_serial(
  cfg: PackConfig,
  files: List((Text, Bytes)),
  git_rev: Option(Text),
  hmac_key: Text
) : Result(PackOutput, PackError)
  return Error(BadAlgorithm(name: cfg.algorithm)) if not valid_algorithm?(cfg.algorithm)
  sorted = files.map(fn(item) (canonical_path(item.0), item.1) end).sort_by(fn(item) item.0 end)
  entries = sorted.map(fn(item)
    PackEntry(path: item.0, size: item.1.size, sha256: Crypto.sha256(item.1).to_hex)
  end)
  pack_with_hashed(cfg, sorted, entries, git_rev, hmac_key)
end

fn pack_entries(
  procs: Processes,
  cfg: PackConfig,
  files: List((Text, Bytes)),
  git_rev: Option(Text),
  hmac_key: Text
) : Result(PackOutput, PackError)
  return Error(BadAlgorithm(name: cfg.algorithm)) if not valid_algorithm?(cfg.algorithm)
  sorted = files.map(fn(item) (canonical_path(item.0), item.1) end).sort_by(fn(item) item.0 end)
  entries = try hash_entries_parallel(procs, sorted, cfg.workers)
  pack_with_hashed(cfg, sorted, entries, git_rev, hmac_key)
end

fn verify_entries(manifest: Manifest, archive: Bytes, hmac_key: Text) : Result(
  List((Text, Bytes)),
  PackError
)
  return Error(BadAlgorithm(name: manifest.algorithm)) if not valid_algorithm?(manifest.algorithm)
  actual_sha = Crypto.sha256(archive).to_hex
  if not Crypto.constant_time_eq?(actual_sha.bytes, manifest.archive_sha256.bytes)
    return Error(ArchiveTampered(expected: manifest.archive_sha256, actual: actual_sha))
  end
  expected_mac = compute_hmac(hmac_key, actual_sha, manifest.entries)
  if not Crypto.constant_time_eq?(expected_mac.bytes, manifest.hmac_sha256.bytes)
    return Error(HmacMismatch)
  end
  tar_bytes = try decompress_payload(manifest.algorithm, archive)
  unpacked = try Compress.tar_unpack(tar_bytes, max_archive_bytes).map_error(
    fn(e) Compression(e) end
  )
  if unpacked.size != manifest.entries.size
    return Error(EntryCountMismatch(expected: manifest.entries.size, actual: unpacked.size))
  end
  var out: List((Text, Bytes)) = []
  var idx = 0
  for item in unpacked
    expected = manifest.entries.get(idx) or return Error(EntryMismatch(path: item.path))
    digest = Crypto.sha256(item.data).to_hex
    if item.path != expected.path or item.data.size != expected.size or digest != expected.sha256
      return Error(EntryMismatch(path: item.path))
    end
    out = out.append((item.path, item.data))
    idx += 1
  end
  Ok(out)
end

fn round_trip_pack_verify(name: Text, body: Text, use_gzip?: Bool) : Result(Text, PackError)
  clean = canonical_path(name)
  return Error(BadConfig(reason: "empty")) if clean.empty?
  alg = if use_gzip?: "gzip" else: "zstd"
  cfg = PackConfig(name: "rt", algorithm: alg, workers: 1, exclude: [])
  packed = try pack_entries_serial(cfg, [(clean, body.bytes)], None, default_hmac_key)
  restored = try verify_entries(packed.manifest, packed.archive, default_hmac_key)
  case restored.first
    Some((_, b)): Ok(b.decode_utf8 or "")
    None: Error(EntryCountMismatch(expected: 1, actual: 0))
  end
end

fn read_git_head(cmd: Command, folder: Text) : Option(Text)
  git_cmd = cmd.allow_programs(["git"]).within(folder)
  case git_cmd.run("git", ["rev-parse", "--short=12", "HEAD"], 5.seconds)
    Ok(out):
      if out.status == 0
        rev = out.stdout.trim
        if rev.empty?: None else: Some(rev)
      else
        None
      end
    Error(_): None
  end
end

fn pack_folder(
  procs: Processes,
  src_files: ReadFiles,
  out_files: Files,
  cmd: Command,
  target_dir: Text,
  out_prefix: Text
) : Result(Manifest, PackError)
  cfg = case src_files.read_text("mopack.toml")
    Ok(text): try parse_config(text)
    Error(_): default_config()
  end
  walked = try src_files.walk(target_dir).map_error(fn(e) Io(e) end)
  prefix = if target_dir == ".": "" else: "#{target_dir}/"
  var loaded: List((Text, Bytes)) = []
  for entry in walked
    if entry.kind == EntryKind.File
      full = "#{prefix}#{entry.name}"
      rel = canonical_path(entry.name)
      if not excluded?(rel, cfg.exclude) and
        not rel.ends_with?(".mopack.zst") and
        not rel.ends_with?(".mopack.gz") and
        not rel.ends_with?(".mopack.json")
        data = try src_files.read_bytes(full).map_error(fn(e) Io(e) end)
        loaded = loaded.append((rel, data))
      end
    end
  end
  rev = read_git_head(cmd, target_dir)
  packed = try pack_entries(procs, cfg, loaded, rev, default_hmac_key)
  ext = if cfg.algorithm == "gzip": "gz" else: "zst"
  archive_name = "#{out_prefix}.mopack.#{ext}"
  manifest_name = "#{out_prefix}.mopack.json"
  try out_files.write_bytes(archive_name, packed.archive).map_error(fn(e) Io(e) end)
  try out_files.write_text(manifest_name, Json.encode(packed.manifest)).map_error(fn(e) Io(e) end)
  Ok(packed.manifest)
end

fn verify_bundle(files: ReadFiles, out_prefix: Text) : Result(Manifest, PackError)
  manifest_text = try files.read_text("#{out_prefix}.mopack.json").map_error(fn(e) Io(e) end)
  manifest = try Json.decode_strict[Manifest](manifest_text).map_error(fn(e) ManifestDecode(e) end)
  ext = if manifest.algorithm == "gzip": "gz" else: "zst"
  archive = try files.read_bytes("#{out_prefix}.mopack.#{ext}").map_error(fn(e) Io(e) end)
  _ = try verify_entries(manifest, archive, default_hmac_key)
  Ok(manifest)
end

test "verify_entries rejects single-field manifest entry tampering even with valid HMAC"
  cfg = PackConfig(name: "entry-tamper", algorithm: "zstd", workers: 1, exclude: [])
  packed = case pack_entries_serial(cfg, [("a.txt", "alpha".bytes)], None, "k")
    Ok(p): p
    Error(e): stop "pack_entries_serial failed: #{e}"
  end
  orig = packed.manifest.entries.first or stop "missing entry"

  bad_path_entries = [PackEntry(path: "evil.txt", size: orig.size, sha256: orig.sha256)]
  bad_path = Manifest(
    name: packed.manifest.name,
    algorithm: packed.manifest.algorithm,
    git_rev: packed.manifest.git_rev,
    entries: bad_path_entries,
    archive_sha256: packed.manifest.archive_sha256,
    hmac_sha256: compute_hmac("k", packed.manifest.archive_sha256, bad_path_entries)
  )
  assert verify_entries(bad_path, packed.archive, "k") == Error(EntryMismatch(path: "a.txt"))

  bad_size_entries = [PackEntry(path: orig.path, size: orig.size + 1, sha256: orig.sha256)]
  bad_size = Manifest(
    name: packed.manifest.name,
    algorithm: packed.manifest.algorithm,
    git_rev: packed.manifest.git_rev,
    entries: bad_size_entries,
    archive_sha256: packed.manifest.archive_sha256,
    hmac_sha256: compute_hmac("k", packed.manifest.archive_sha256, bad_size_entries)
  )
  assert verify_entries(bad_size, packed.archive, "k") == Error(EntryMismatch(path: "a.txt"))

  bad_sha_entries = [PackEntry(path: orig.path, size: orig.size, sha256: "0000")]
  bad_sha = Manifest(
    name: packed.manifest.name,
    algorithm: packed.manifest.algorithm,
    git_rev: packed.manifest.git_rev,
    entries: bad_sha_entries,
    archive_sha256: packed.manifest.archive_sha256,
    hmac_sha256: compute_hmac("k", packed.manifest.archive_sha256, bad_sha_entries)
  )
  assert verify_entries(bad_sha, packed.archive, "k") == Error(EntryMismatch(path: "a.txt"))

  sub = Files.in_memory({"pkg/hello.txt": "hi"})
  cmd = Command.fake(Command.replies([]))
  procs = Processes.simulated(7)
  sub_manifest = case pack_folder(procs, sub.read_only, sub, cmd, "pkg", "sub")
    Ok(m): m
    Error(e): stop "pack_folder subdir failed: #{e}"
  end
  assert sub_manifest.entries.size == 1
  assert verify_bundle(sub.read_only, "sub") == Ok(sub_manifest)

  for use_gzip? in [false, true]
    assert round_trip_pack_verify("plain.txt", "", use_gzip?) == Ok("")
    assert round_trip_pack_verify("./nested/hello world.txt", "héllo 🌍\nline2", use_gzip?) ==
      Ok("héllo 🌍\nline2")
    assert round_trip_pack_verify("   ", "body", use_gzip?) is Error(_)
  end
end
