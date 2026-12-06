module BytesBuilder
expose BytesBuilder,
new,
from_bytes,
size,
empty?,
build,
push_byte,
push_bytes,
push_text,
push_zeroes,
push_u16_be,
push_u16_le,
push_u32_be,
push_u32_le,
push_i64_be,
push_i64_le,
push_f32_be,
push_f32_le,
push_f64_be,
push_f64_le

struct BytesBuilder
  bytes: Bytes
end

fn new() : BytesBuilder
  examples
    BytesBuilder.new().size == 0
  end

  BytesBuilder(bytes: Bytes.empty)
end

fn from_bytes(bytes: Bytes) : BytesBuilder
  examples
    BytesBuilder.from_bytes(Bytes.from_list([1, 2])).size == 2
  end

  BytesBuilder(bytes: bytes)
end

fn size(builder: BytesBuilder) : Int
  builder.bytes.size
end

fn empty?(builder: BytesBuilder) : Bool
  builder.bytes.empty?
end

fn build(builder: BytesBuilder) : Bytes
  builder.bytes
end

fn push_byte(builder: BytesBuilder, byte: Byte) : BytesBuilder
  examples
    BytesBuilder.new().push_byte(65).build == Bytes.from_list([65])
  end

  BytesBuilder(bytes: builder.bytes.push(byte))
end

fn push_bytes(builder: BytesBuilder, bytes: Bytes) : BytesBuilder
  examples
    BytesBuilder.new().push_bytes(Bytes.from_list([1, 2])).build == Bytes.from_list([1, 2])
  end

  BytesBuilder(bytes: builder.bytes.concat(bytes))
end

fn push_text(builder: BytesBuilder, text: Text) : BytesBuilder
  examples
    BytesBuilder.new().push_text("é").build == "é".bytes
  end

  builder.push_bytes(text.bytes)
end

fn push_zeroes(builder: BytesBuilder, count: Int) : BytesBuilder
  examples
    BytesBuilder.new().push_zeroes(2).build == Bytes.from_list([0, 0])
  end

  builder.push_bytes(Bytes.zeroed(count))
end

fn push_u16_be(builder: BytesBuilder, value: Int) : BytesBuilder
  builder.push_bytes(Bytes.from_u16_be(value))
end

fn push_u16_le(builder: BytesBuilder, value: Int) : BytesBuilder
  builder.push_bytes(Bytes.from_u16_le(value))
end

fn push_u32_be(builder: BytesBuilder, value: Int) : BytesBuilder
  builder.push_bytes(Bytes.from_u32_be(value))
end

fn push_u32_le(builder: BytesBuilder, value: Int) : BytesBuilder
  builder.push_bytes(Bytes.from_u32_le(value))
end

fn push_i64_be(builder: BytesBuilder, value: Int) : BytesBuilder
  builder.push_bytes(Bytes.from_i64_be(value))
end

fn push_i64_le(builder: BytesBuilder, value: Int) : BytesBuilder
  builder.push_bytes(Bytes.from_i64_le(value))
end

fn push_f32_be(builder: BytesBuilder, value: Float) : BytesBuilder
  builder.push_bytes(Bytes.from_f32_be(value))
end

fn push_f32_le(builder: BytesBuilder, value: Float) : BytesBuilder
  builder.push_bytes(Bytes.from_f32_le(value))
end

fn push_f64_be(builder: BytesBuilder, value: Float) : BytesBuilder
  builder.push_bytes(Bytes.from_f64_be(value))
end

fn push_f64_le(builder: BytesBuilder, value: Float) : BytesBuilder
  builder.push_bytes(Bytes.from_f64_le(value))
end

test "builder appends bytes text and zeroes"
  builder = BytesBuilder.new().push_byte(65).push_text("β").push_zeroes(1)
  assert builder.size == 4
  assert not builder.empty?
  assert builder.build == Bytes.from_list([65, 206, 178, 0])
  assert BytesBuilder.new().empty?
end

test "appending preserves an older holder"
  original = BytesBuilder.new().push_byte(65)
  extended = original.push_byte(66).push_bytes(Bytes.from_list([67]))
  assert original.build == Bytes.from_list([65])
  assert extended.build == Bytes.from_list([65, 66, 67])
end

test "concat joins bytes and find searches from an index"
  assert Bytes.from_list([1, 2]).concat(Bytes.from_list([3])) == Bytes.from_list([1, 2, 3])
  assert Bytes.from_list([1, 2, 1, 2]).find(Bytes.from_list([1, 2]), 0) == Some(0)
  assert Bytes.from_list([1, 2, 1, 2]).find(Bytes.from_list([1, 2]), 1) == Some(2)
  assert Bytes.from_list([1, 2]).find(Bytes.empty, 2) == Some(2)
  assert Bytes.from_list([1, 2]).find(Bytes.empty, 3) == None
  assert Bytes.from_list([1, 2]).find(Bytes.from_list([3]), 0) == None
end

test "integer endian packing and unpacking"
  assert Bytes.from_u16_le(513) == Bytes.from_list([1, 2])
  assert Bytes.from_u32_le(67305985) == Bytes.from_list([1, 2, 3, 4])
  assert Bytes.from_i64_le(-2).to_list == [254, 255, 255, 255, 255, 255, 255, 255]
  packed = BytesBuilder.new().push_u16_be(513).push_u16_le(513).push_u32_be(67305985).push_u32_le(
    67305985
  ).push_i64_be(1).push_i64_le(1).build
  assert packed.u16_be_at(0) == Some(513)
  assert packed.u16_le_at(2) == Some(513)
  assert packed.u32_be_at(4) == Some(67305985)
  assert packed.u32_le_at(8) == Some(67305985)
  assert packed.i64_be_at(12) == Some(1)
  assert packed.i64_le_at(20) == Some(1)
  assert packed.u16_le_at(27) == None
end

test "float endian packing and unpacking"
  packed = BytesBuilder.new().push_f32_be(1.5).push_f32_le(-2.5).push_f64_be(1.5).push_f64_le(-2.5)
    .build
  assert packed.size == 24
  assert packed.f32_be_at(0) == Some(1.5)
  assert packed.f32_le_at(4) == Some(-2.5)
  assert packed.f64_be_at(8) == Some(1.5)
  assert packed.f64_le_at(16) == Some(-2.5)
  assert packed.f32_be_at(21) == None
  assert Bytes.from_f32_be(1.5) == Bytes.from_list([63, 192, 0, 0])
  assert Bytes.from_f32_le(1.5) == Bytes.from_list([0, 0, 192, 63])
  assert Bytes.from_f64_be(1.5) == Bytes.from_list([63, 248, 0, 0, 0, 0, 0, 0])
end

test "Int bitwise operations use two's complement"
  assert 6.bit_and(3) == 2
  assert 6.bit_or(3) == 7
  assert 6.bit_xor(3) == 5
  assert (-1).bit_not == 0
  assert 1.shl(63) == -9223372036854775807 - 1
  assert (-8).shr(1) == -4
  assert (-8).ushr(1) == 9223372036854775804
end

test "Float math operations"
  zero = 0.0.to_float
  one = 1.0.to_float
  e = 2.718281828459045.to_float
  hundred = 100.0.to_float
  two = 2.0.to_float
  assert Float.sin(zero) == 0.0
  assert Float.cos(zero) == 1.0
  assert Float.tan(zero) == 0.0
  assert Float.asin(zero) == 0.0
  assert Float.acos(one) == 0.0
  assert Float.atan2(one, one) == 0.7853981633974483.to_float
  assert Float.exp(one) == e
  assert Float.ln(e) == 1.0.to_float
  assert Float.log10(hundred) == 2.0.to_float
  assert Float.pow(two, 3.0.to_float) == 8.0.to_float
end

test "differential check against List(Byte) model across 150 mixed pushes"
  var builder = BytesBuilder.new()
  var model: List(Byte) = []
  var seed = 2026
  for step in 0..150
    seed = (seed * 1103515245 + 12345) % 2147483647
    op = seed % 7
    snapshot = builder
    snapshot_len = model.size
    offset = model.size
    if op == 0
      b = (seed % 256).to_byte or b'\0'
      builder = builder.push_byte(b)
      model = model.append(b)
    else if op == 1
      chunk = "mo-#{step % 17}-é"
      builder = builder.push_text(chunk)
      model = model.concat(chunk.bytes.to_list)
    else if op == 2
      zeros = seed % 6
      builder = builder.push_zeroes(zeros)
      for _ in 0..zeros
        model = model.append(b'\0')
      end
    else if op == 3
      v = seed % 65536
      builder = builder.push_u16_be(v)
      model = model.concat(Bytes.from_u16_be(v).to_list)
      assert builder.build.u16_be_at(offset) == Some(v)
    else if op == 4
      v = seed % 65536
      builder = builder.push_u16_le(v)
      model = model.concat(Bytes.from_u16_le(v).to_list)
      assert builder.build.u16_le_at(offset) == Some(v)
    else if op == 5
      v = seed % 4294967296
      builder = builder.push_u32_be(v)
      model = model.concat(Bytes.from_u32_be(v).to_list)
      assert builder.build.u32_be_at(offset) == Some(v)
    else
      v = seed - 1000000000
      builder = builder.push_i64_le(v)
      model = model.concat(Bytes.from_i64_le(v).to_list)
      assert builder.build.i64_le_at(offset) == Some(v)
    end
    assert builder.size == model.size
    assert builder.empty? == model.empty?
    assert builder.build.to_list == model
    assert snapshot.size == snapshot_len
  end
end
