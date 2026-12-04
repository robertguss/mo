module Compress
expose CompressError(..),
gzip,
gunzip,
deflate,
inflate,
zstd_compress,
zstd_decompress,
TarEntry(..),
TarKind(..),
tar_pack,
tar_unpack
use BytesBuilder

enum CompressError
  InvalidLimit(limit: Int)
  OutputLimit(limit: Int)
  InvalidData(reason: Text)
end

fn gzip(bytes: Bytes) : Result(Bytes, CompressError)
  Compress.gzip_raw(bytes).map_error(fn(reason) InvalidData(reason: reason) end)
end

fn gunzip(bytes: Bytes, max_bytes: Int) : Result(Bytes, CompressError)
  decompress(Compress.gunzip_raw(bytes, max_bytes), max_bytes)
end

fn deflate(bytes: Bytes) : Result(Bytes, CompressError)
  Compress.deflate_raw(bytes).map_error(fn(reason) InvalidData(reason: reason) end)
end

fn inflate(bytes: Bytes, max_bytes: Int) : Result(Bytes, CompressError)
  decompress(Compress.inflate_raw(bytes, max_bytes), max_bytes)
end

fn zstd_compress(bytes: Bytes) : Result(Bytes, CompressError)
  Compress.zstd_compress_raw(bytes).map_error(fn(reason) InvalidData(reason: reason) end)
end

fn zstd_decompress(bytes: Bytes, max_bytes: Int) : Result(Bytes, CompressError)
  decompress(Compress.zstd_decompress_raw(bytes, max_bytes), max_bytes)
end

fn decompress(result: Result(Bytes, Text), limit: Int) : Result(Bytes, CompressError)
  result.map_error(fn(error)
    case error
      "invalid_limit": InvalidLimit(limit: limit)
      "output_limit": OutputLimit(limit: limit)
      _: InvalidData(reason: error)
    end
  end)
end

test "all decompressors reject output at one byte past the requested budget"
  data = "a".repeat(65536).bytes
  assert gzip(data) is Ok(gz)
  assert deflate(data) is Ok(df)
  assert zstd_compress(data) is Ok(zs)
  assert gunzip(gz, 65536) == Ok(data)
  assert inflate(df, 65536) == Ok(data)
  assert zstd_decompress(zs, 65536) == Ok(data)
  assert gunzip(gz, 65535) == Error(OutputLimit(limit: 65535))
  assert inflate(df, 65535) == Error(OutputLimit(limit: 65535))
  assert zstd_decompress(zs, 65535) == Error(OutputLimit(limit: 65535))
  assert zstd_decompress(zs.concat(zs), 65536) == Error(OutputLimit(limit: 65536))
  assert gunzip(gz, -1) == Error(InvalidLimit(limit: -1))
  assert gunzip(gz, 16777217) == Error(InvalidLimit(limit: 16777217))
  assert inflate(df.concat("trailing".bytes), 65536) is Error(InvalidData(reason: _))
end

enum TarKind
  Regular
  Directory
  Symlink(Text)
  HardLink(Text)
end

struct TarEntry
  path: Text
  kind: TarKind
  data: Bytes
  mode: Int
  mtime: Int
end

fn tar_pack(entries: List(TarEntry)) : Result(Bytes, CompressError)
  var archive = BytesBuilder.new()
  for entry in entries
    link = case entry.kind
      Symlink(target) | HardLink(target): target
      Regular | Directory: ""
    end
    if entry.path.empty? or entry.path.contains?("\u{0}") or link.contains?("\u{0}")
      return Error(InvalidData(reason: "bad tar entry name"))
    end
    if entry.mode < 0 or entry.mode > 4095
      return Error(InvalidData(reason: "bad tar entry mode"))
    end
    if entry.kind != Regular and not entry.data.empty?
      return Error(InvalidData(reason: "only regular tar entries carry data"))
    end
    var attributes = []
    if entry.path.byte_count > 100
      attributes = attributes.append(pax_line("path", entry.path))
    end
    if link.byte_count > 100
      attributes = attributes.append(pax_line("linkpath", link))
    end
    if entry.mtime < 0 or entry.mtime > 8589934591
      attributes = attributes.append(pax_line("mtime", entry.mtime.to_text))
    end
    size = entry.data.size
    if size > 8589934591
      return Error(InvalidData(reason: "tar entry size exceeds USTAR field"))
    end
    pax = attributes.join("").bytes
    if not pax.empty?
      archive = archive.push_bytes(header("PaxHeaders/entry", b'x', "", 420, 0, pax.size))
      archive = payload(archive, pax)
    end
    kind = case entry.kind
      Regular: b'0'
      Directory: b'5'
      Symlink(_): b'2'
      HardLink(_): b'1'
    end
    name = if entry.path.byte_count <= 100: entry.path else: "entry"
    link_name = if link.byte_count <= 100: link else: ""
    time = if entry.mtime >= 0 and entry.mtime <= 8589934591: entry.mtime else: 0
    archive = archive.push_bytes(header(name, kind, link_name, entry.mode, time, size))
    archive = payload(archive, entry.data)
  end
  Ok(archive.push_zeroes(1024).build)
end

fn payload(archive: BytesBuilder, bytes: Bytes) : BytesBuilder
  archive.push_bytes(bytes).push_zeroes((512 - bytes.size % 512) % 512)
end

fn pax_line(name: Text, value: Text) : Text
  line = " #{name}=#{value}\n"
  var length = line.byte_count + 1
  while length != line.byte_count + length.to_text.byte_count
    length = line.byte_count + length.to_text.byte_count
  end
  "#{length}#{line}"
end

fn octal(value: Int, digits: Int) : Text
  var n = value
  var out = []
  for _ in 0..digits
    out = out.append((n % 8).to_text)
    n = n / 8
  end
  out.reverse.join("")
end

fn octal_field(value: Int, width: Int) : Bytes
  octal(value, width - 1).bytes.push(b'\0')
end

fn text_field(value: Text, width: Int) : Bytes
  value.bytes.concat(Bytes.zeroed(width - value.byte_count))
end

fn header(name: Text, kind: Byte, link: Text, mode: Int, time: Int, size: Int) : Bytes
  var prefix = BytesBuilder.new().push_bytes(text_field(name, 100)).push_bytes(octal_field(mode, 8))
  prefix = prefix.push_bytes(octal_field(0, 8)).push_bytes(octal_field(0, 8))
  prefix = prefix.push_bytes(octal_field(size, 12)).push_bytes(octal_field(time, 12))
  var suffix = BytesBuilder.new().push_byte(kind).push_bytes(text_field(link, 100))
  suffix = suffix.push_bytes(text_field("ustar", 6)).push_text("00").push_zeroes(247)
  before = prefix.build
  after = suffix.build
  sum = tar_sum(before) + 8 * 32 + tar_sum(after)
  checksum = octal(sum, 6).bytes.push(b'\0').push(b' ')
  before.concat(checksum).concat(after)
end

fn tar_sum(bytes: Bytes) : Int
  var sum = 0
  for index in 0..bytes.size
    b = bytes.get(index) or stop "tar byte index"
    sum += b.to_int
  end
  sum
end

fn tar_unpack(bytes: Bytes, max_bytes: Int) : Result(List(TarEntry), CompressError)
  return Error(InvalidLimit(limit: max_bytes)) if max_bytes < 0 or max_bytes > 16777216
  var cursor = 0
  var total = 0
  var entries = []
  var global = {}
  var next_pax = {}
  while cursor <= bytes.size - 512
    head = bytes.slice(cursor, cursor + 512)
    cursor += 512
    if tar_sum(head) == 0
      if cursor <= bytes.size - 512 and tar_sum(bytes.slice(cursor, cursor + 512)) == 0
        return Ok(entries)
      end
      return Error(InvalidData(reason: "truncated tar end marker"))
    end
    expected = try read_octal(head.slice(148, 156)).to_result(
      InvalidData(reason: "bad tar checksum")
    )
    computed = tar_sum(head.slice(0, 148)) + 8 * 32 + tar_sum(head.slice(156, 512))
    return Error(InvalidData(reason: "tar checksum mismatch")) if expected != computed
    magic = head.slice(257, 263)
    return Error(InvalidData(reason: "expected USTAR")) if magic != "ustar".bytes.push(b'\0')
    raw_sz = try read_octal(head.slice(124, 136)).to_result(InvalidData(reason: "bad tar size"))
    flag = head.get(156) or b'\0'
    is_pax? = flag == b'x' or flag == b'g'
    fields = global.merge(next_pax)
    size = if is_pax?: raw_sz else: try pax_int(fields, "size", raw_sz)
    return Error(InvalidData(reason: "truncated tar payload")) if size < 0 or
      size > bytes.size - cursor
    return Error(OutputLimit(limit: max_bytes)) if size > max_bytes - total
    total += size
    body = bytes.slice(cursor, cursor + size)
    cursor += size + (512 - size % 512) % 512
    if is_pax?
      attrs = try pax_fields(body)
      if flag == b'g'
        global = global.merge(attrs)
      else
        next_pax = next_pax.merge(attrs)
      end
      continue
    end
    next_pax = {}
    name = try read_text(head.slice(0, 100))
    prefix = try read_text(head.slice(345, 500))
    fallback_path = if prefix.empty?: name else: "#{prefix}/#{name}"
    path = fields.get("path") or fallback_path
    link = fields.get("linkpath") or (try read_text(head.slice(157, 257)))
    mode = try read_octal(head.slice(100, 108)).to_result(InvalidData(reason: "bad tar mode"))
    raw_time = try read_octal(head.slice(136, 148)).to_result(InvalidData(reason: "bad tar mtime"))
    time = try pax_time(fields, raw_time)
    kind = case flag
      b'\0' | b'0': Regular
      b'5': Directory
      b'2': Symlink(link)
      b'1': HardLink(link)
      _: return Error(InvalidData(reason: "unsupported tar entry type"))
    end
    entries = entries.append(TarEntry(path: path, kind: kind, data: body, mode: mode, mtime: time))
  end
  Error(InvalidData(reason: "missing tar end marker"))
end

fn read_text(field: Bytes) : Result(Text, CompressError)
  limit = field.find(Bytes.from_list([b'\0']), 0) or field.size
  field.slice(0, limit).decode_utf8.to_result(InvalidData(reason: "tar field is not UTF-8"))
end

fn read_octal(field: Bytes) : Option(Int)
  text = try read_text(field).ok
  var out = 0
  for char in text.trim.chars
    return None if char < '0' or char > '7'
    out = try (try out.checked_mul(8)).checked_add(char.code - '0'.code)
  end
  Some(out)
end

fn pax_int(fields: Map(Text, Text), key: Text, default: Int) : Result(Int, CompressError)
  case fields.get(key)
    None: Ok(default)
    Some(raw): raw.to_int.to_result(InvalidData(reason: "bad PAX size"))
  end
end

fn pax_time(fields: Map(Text, Text), default: Int) : Result(Int, CompressError)
  case fields.get("mtime")
    None: Ok(default)
    Some(raw):
      whole = raw.split_once(".").map(fn(p) p.0 end) or raw
      whole.to_int.to_result(InvalidData(reason: "bad PAX mtime"))
  end
end

fn pax_fields(bytes: Bytes) : Result(Map(Text, Text), CompressError)
  var entries = {}
  var cursor = 0
  invalid = InvalidData(reason: "invalid PAX record")
  while cursor < bytes.size
    separator = try bytes.find(" ".bytes, cursor).to_result(invalid)
    digits = try bytes.slice(cursor, separator).decode_utf8.to_result(invalid)
    length = try digits.to_int.to_result(invalid)
    if length > bytes.size - cursor or length <= separator + 2 - cursor
      return Error(invalid)
    end
    end_at = cursor + length
    return Error(invalid) if bytes.get(end_at - 1) != Some(b'\n')
    text = try bytes.slice(separator + 1, end_at - 1).decode_utf8.to_result(invalid)
    (name, value) = try text.split_once("=").to_result(invalid)
    return Error(invalid) if name.empty?
    entries = entries.set(name, value)
    cursor = end_at
  end
  Ok(entries)
end

test "USTAR and PAX round trip regular files, directories and links"
  entries = [
    TarEntry(path: "dir/", kind: Directory, data: "".bytes, mode: 493, mtime: 1),
    TarEntry(
      path: "dir/#{"é".repeat(70)}",
      kind: Regular,
      data: "content".bytes,
      mode: 420,
      mtime: -1
    ),
    TarEntry(path: "sym", kind: Symlink("dir/file"), data: "".bytes, mode: 511, mtime: 12)
  ]
  assert tar_pack(entries) is Ok(packed)
  assert tar_unpack(packed, 32768) == Ok(entries)
  assert tar_unpack(packed, 6) == Error(OutputLimit(limit: 6))
  assert tar_unpack(packed.slice(0, packed.size - 513), 32768).error?
end
