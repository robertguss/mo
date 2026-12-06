module Uuid
expose Uuid, parse, to_text, to_bytes, v4, v4_from_bytes, v7, v7_at, to_ulid, parse_ulid, ulid
use BytesBuilder

struct Uuid
  data: Bytes
end

alphabet = "0123456789ABCDEFGHJKMNPQRSTVWXYZ"
epoch = Time.parse("1970-01-01T00:00:00Z") or stop "Unix epoch"

fn to_bytes(id: Uuid) : Bytes
  id.data
end

fn to_text(id: Uuid) : Text
  hex = id.data.to_hex
  "#{hex.slice(0, 8)}-#{hex.slice(8, 12)}-#{hex.slice(12, 16)}-#{hex.slice(16, 20)}-#{hex.slice(
    20,
    32
  )}"
end

fn parse(text: Text) : Option(Uuid)
  promise "every parsed UUID round-trips through to_text and to_ulid"
    case result
      None: true
      Some(id): parse(id.to_text) == Some(id) and parse_ulid(id.to_ulid) == Some(id)
    end
  end

  parts = text.split("-")
  return None if parts.map(fn(part) part.byte_count end) != [8, 4, 4, 4, 12]
  data = try Bytes.from_hex(parts.join(""))
  Some(Uuid(data: data))
end

fn v4(rng: SecureRandom) : Uuid
  v4_from_bytes(rng.bytes(16)) or stop "UUIDv4 random bytes"
end

fn v4_from_bytes(data: Bytes) : Option(Uuid)
  promise "every 16-byte input builds a UUIDv4 that round-trips through text and ULID"
    case result
      None: data.size != 16
      Some(id): parse(id.to_text) == Some(id) and
        parse_ulid(id.to_ulid) == Some(id) and
        id.to_bytes.size == 16
    end
  end

  return None if data.size != 16
  version = byte_at(data, 6).bit_and(15).bit_or(64)
  variant = byte_at(data, 8).bit_and(63).bit_or(128)
  var out = BytesBuilder.from_bytes(data.slice(0, 6)).push_byte(byte(version))
  out = out.push_byte(byte(byte_at(data, 7))).push_byte(byte(variant))
  Some(Uuid(data: out.push_bytes(data.slice(9, 16)).build))
end

fn v7(clock: Clock, rng: SecureRandom) : Option(Uuid)
  v7_at(clock.now, rng.bytes(10))
end

fn milliseconds(time: Time) : Option(Int)
  return None if time < epoch
  Some((time - epoch).in_milliseconds)
end

fn time_prefix(time: Time) : Option(BytesBuilder)
  ms = try milliseconds(time)
  return None if ms >= 281474976710656
  bytes = BytesBuilder.new().push_i64_be(ms).build.slice(2, 8)
  Some(BytesBuilder.from_bytes(bytes))
end

fn v7_at(time: Time, entropy: Bytes) : Option(Uuid)
  return None if entropy.size != 10
  prefix = try time_prefix(time)
  version = byte_at(entropy, 0).bit_and(15).bit_or(112)
  variant = byte_at(entropy, 2).bit_and(63).bit_or(128)
  head = prefix.push_byte(byte(version)).push_byte(byte(byte_at(entropy, 1)))
  Some(Uuid(data: head.push_byte(byte(variant)).push_bytes(entropy.slice(3, 10)).build))
end

fn ulid(clock: Clock, rng: SecureRandom) : Option(Uuid)
  prefix = try time_prefix(clock.now)
  Some(Uuid(data: prefix.push_bytes(rng.bytes(10)).build))
end

fn byte(n: Int) : Byte
  n.to_byte or stop "byte from UUID bit field"
end

fn byte_at(data: Bytes, index: Int) : Int
  (data.get(index) or stop "UUID byte index").to_int
end

fn to_ulid(id: Uuid) : Text
  var out = []
  var bits = 2
  var buffer = 0
  for i in 0..16
    buffer = buffer.shl(8).bit_or(byte_at(id.data, i))
    bits += 8
    while bits >= 5
      bits -= 5
      index = buffer.ushr(bits).bit_and(31)
      out = out.append(alphabet.slice(index, index + 1))
    end
    buffer = buffer.bit_and(1.shl(bits) - 1)
  end
  out.join("")
end

fn parse_ulid(text: Text) : Option(Uuid)
  promise "every parsed ULID round-trips through to_ulid and to_text"
    case result
      None: true
      Some(id): parse_ulid(id.to_ulid) == Some(id) and parse(id.to_text) == Some(id)
    end
  end

  return None if text.byte_count != 26
  digits = text.ascii_uppercase.chars
  first = try digits.first
  var buffer = try alphabet.find(first.to_text)
  return None if buffer > 7
  var bits = 3
  var out = BytesBuilder.new()
  for character in digits.drop(1)
    digit = try alphabet.find(character.to_text)
    buffer = buffer.shl(5).bit_or(digit)
    bits += 5
    if bits >= 8
      bits -= 8
      out = out.push_byte(byte(buffer.ushr(bits)))
      buffer = buffer.bit_and(1.shl(bits) - 1)
    end
  end
  Some(Uuid(data: out.build))
end

test "UUIDv4 and UUIDv7 set the version and IETF variant bits"
  random = Bytes.from_hex("ffffffffffffffffffffffffffffffff") or stop "fixture"
  id = v4_from_bytes(random) or stop "UUIDv4"
  assert id.to_text == "ffffffff-ffff-4fff-bfff-ffffffffffff"
  assert parse(id.to_text) == Some(id)
  assert v4_from_bytes(random.slice(1, 16)) == None
  time = Time.parse("2022-02-22T19:22:22Z") or stop "fixture"
  entropy = Bytes.from_hex("0cc318c4dc0c0c07398f") or stop "fixture"
  actual = v7_at(time, entropy) or stop "UUIDv7"
  assert actual.to_text == "017f22e2-79b0-7cc3-98c4-dc0c0c07398f"
  assert v7_at(epoch - 1.millisecond, entropy) == None
  assert parse("017f22e279b0-7cc3-98c4-dc0c0c07398f") == None
end

test "ULID round trips leading zero bits and the maximum value"
  max = "7ZZZZZZZZZZZZZZZZZZZZZZZZZ"
  id = parse_ulid(max) or stop "ULID"
  assert id.to_text == "ffffffff-ffff-ffff-ffff-ffffffffffff"
  assert id.to_ulid == max
  assert parse_ulid("8ZZZZZZZZZZZZZZZZZZZZZZZZZ") == None
  assert parse_ulid("01arz3ndektsv4rrffq69g5fav").map(to_ulid) == Some("01ARZ3NDEKTSV4RRFFQ69G5FAV")
end
