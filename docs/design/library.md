# Where the library is implemented

This is a map of Mo's core library: every function
of reference section 14, and every operator that section 3 defines on a
built-in type, with where it is implemented. It belongs to Architecture v0.1
(`architecture.md`) and points into two of its contracts, `crates/mo-def/defs/prims.def`
and `crates/mo-def/defs/hostops.def` (`bytecode.md` sections 6 and 7). `sh ci/library_map.sh`
checks that this map and those two tables agree, and that each
primitive's Core route exists in both Rust (`crates/mo-def/defs/ops.def`) and Lean's codec tables. Arithmetic
instruction routes are checked too. The explicit lowering recipes and the
two existing unmodeled quoted-text helpers are listed in
`formal/TRANSLATION.md`; a new primitive without a Core route fails the check.

The runtime-owned store operations in the `STOREOP` section of `hostops.def`
are not library functions. `LOAD` reads a snapshot and consecutive messages,
`APPEND` commits the next message, and `SNAPSHOT` replaces state and prunes the
covered log. `crates/mo-service/` implements all three for disk and in-memory SQLite.
The separate `FAILUREOP` table names typed capture, listing, bounded metadata catalog, indexed pair lookup, export and summary operations. Capture atomically writes a diagnostic pair and retention changes, reporting committed, clean refusal or unsafe outcome; none changes recovery state.
No handler receives the store capability, and no checker signature, Core form
or bytecode operation exposes it. See [saved state](saved-state.md).

The runtime-only `LISTENEROP` section of `hostops.def` is not a library family
either. `NOW`, `WAIT`, `ACCEPT`, `READ`, `WRITE`, `AUTH`, `HALF_CLOSE` and `CLOSE`
are the operations the private MCP server calls on its listener. `crates/mo-service/src/listener.rs`
implements all eight for real sockets and its fake. No handler receives the listener,
and it has no Mo type, checker signature, Core form or bytecode operation.

The `SIMOP` section is VM-handled, not host-dispatched. Those rows carry no
fixed Mo signature: a checked service/tool selector supplies the types.
The map prefixes their row IDs with `SIM_` to distinguish this family.

## The rule

The library is written in Mo wherever it can be. Rust
implements only what Mo can't express or must be fast: arithmetic and
conversions, text and byte operations, the basic list, map and set
operations, and the capability operations (architecture section 7). Every
function that takes a function as a parameter is Mo code in `lib/`, so Rust never
calls back into Mo (`bytecode.md` section 6).

Two facts settle most of the choices that rule leaves open:

- **Order is Mo code.** The order of a record, a choice type, a tuple or a list
  is a `compare` function that lowering generates (architecture 4.3,
  `bytecode.md` section 8). So everything that sorts or picks the smallest
  element is Mo code, `sort`, `min` and `max` as well as `sort_by`: a
  primitive would have to call `compare` back.
- **Equality and hashing are not.** The VM compares and hashes any value
  structurally, without running Mo code (`bytecode.md` section 8). So
  `contains?`, `unique`, `to_set`, and the map and set operations, set algebra
  included, are primitives.

## The six places

| Where | Implemented as | The third column gives |
| --- | --- | --- |
| instruction | an instruction of `bytecode.md` section 4.4, on immediates | the instruction family, and the type it works at |
| primitive | Rust in `crates/mo-prim/`, called by the `prim` instruction (`bytecode.md` 4.6) | its id in `crates/mo-def/defs/prims.def` |
| host | a capability operation in `crates/mo-host/`, called by the `host` instruction (`bytecode.md` 7) | its id in `crates/mo-def/defs/hostops.def` |
| generic | the VM's structural equality and hashing, driven by the type table (`bytecode.md` 8) | what runs it |
| lowering | Core that lowering writes in place, or generates for each type (architecture 4.3) | what it becomes |
| Mo | Mo code in `lib/` | its file |

The fourth column gives the reason for a choice that the rule doesn't make by
itself.

Lowering also emits primitives that implement no library name. Their names
start with `%`, which no Mo name can (reference 2.3), and they sit in their
types' sections below: `List.%empty`, `Map.%empty` and `Map.%literal_insert`
for literals; `Text.%concat` for interpolation; `Text.%quoted` and
`Char.%quoted` for text forms; `Text.%compare`, `BigInt.%compare` and
`Bytes.%compare` for order; `BigInt`'s arithmetic operators; and
`Text.%structural`, the VM's structural text form, for the details of a
failed assertion.

## How `sh ci/library_map.sh` checks it

`ci/library_map.sh` reads the tables below. Each section is about one type,
whose module is the first word of its heading. A row whose second column is
`primitive` or `host` names exactly one id in its third column, in backticks.
That id must be a line of `prims.def` or `hostops.def`, in the section's module,
and when the row's first column starts with a function's name, the line has
that name. Every line of the two tables must have exactly one such row. A `Mo`
row names its file, which reference 2.1 names after the module: `FileError`'s
is `lib/file-error.mo`. Any other id in backticks must be a line of one of the
tables, the second column must be one of the six places, and no function has
two rows in a section.

## Every type

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| hashing, for map keys and set members | generic | the map and set primitives, with SipHash-1-3 (`bytecode.md` 8) | |
| `x.compare(y)` (D232), the order `sort`, `sort_by`, `sort_by_desc`, `min` and `max` use, and `<` on tuples, lists, records and choice types | lowering | generated for each type with `Order`: the type's own `compare` where it has one; for the immediates of `bytecode.md` 4.4, `lt` and `eq`, except for `Float`, whose order is `cmp_float`, with not-a-number last; `Equal` for `Unit`; `Text.%compare`, `BigInt.%compare` and `Bytes.%compare`; tuples part by part from the left, lists element by element, records field by field and choice types case by case, in declaration order | the text forms and the order programs see are Mo functions, not VM operations (`bytecode.md` 8). Mo code in `lib/` orders with `compare`, not `<`, because `<` on floats follows IEEE 754 and leaves not-a-number unordered |
| `to_text`, at a type without its own, and `#{x}` in a text | lowering | generated for each type with `Text`, in the form that looks like code (reference 9.2): from the built-in types' `to_text`, with `Text.%quoted` and `Char.%quoted` for texts and characters inside another value, joined with `Text.%concat` | as for `compare` |

## Bool

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `a and b`, `a or b` | lowering | a `branch`: the right side is computed only when the left doesn't decide | no function can skip computing an argument (reference 13.1) |
| `a implies b` | lowering | `not a or b`, as a `branch` | as for `and` |
| `not a` | instruction | `not` | |
| `a == b`, `a != b` | instruction | `eq` at `bool`, and `not` for `!=` | |
| `a < b`, `a <= b`, `a > b`, `a >= b` | instruction | `lt` and `le` at `bool`, `false` first; `>` and `>=` swap the operands | |
| `to_text` | lowering | `"true"` or `"false"`, by a `branch` | |

## Int

`bytecode.md` 4.4: numeric functions other than the operators and generated
`compare` are primitives.

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `a + b`, `a - b`, `a * b` | instruction | `add`, `sub` and `mul` at `int` | |
| `a / b`, `a % b` | instruction | `div` and `rem` at `int` | |
| `-a` | instruction | `neg` at `int` | |
| `a == b`, `a != b` | instruction | `eq` at `int`, and `not` for `!=` | |
| `a < b`, `a <= b`, `a > b`, `a >= b` | instruction | `lt` and `le` at `int`; `>` and `>=` swap the operands | |
| `compare(b)`, also `Int.compare(a, b)` | lowering | native Order lowering, as for every type with Order; qualified `T.compare` and `T.to_text` lower through the ability proof (D285) | no new primitive |
| `abs` | primitive | `INT_ABS` | |
| `min(b)` | primitive | `INT_MIN` | |
| `max(b)` | primitive | `INT_MAX` | |
| `pow(n)` | primitive | `INT_POW` | |
| `floor_div(b)` | primitive | `INT_FLOOR_DIV` | |
| `floor_mod(b)` | primitive | `INT_FLOOR_MOD` | |
| `wrapping_add(b)` | primitive | `INT_WRAPPING_ADD` | |
| `wrapping_sub(b)` | primitive | `INT_WRAPPING_SUB` | |
| `wrapping_mul(b)` | primitive | `INT_WRAPPING_MUL` | |
| `saturating_add(b)` | primitive | `INT_SATURATING_ADD` | |
| `saturating_sub(b)` | primitive | `INT_SATURATING_SUB` | |
| `saturating_mul(b)` | primitive | `INT_SATURATING_MUL` | |
| `checked_add(b)` | primitive | `INT_CHECKED_ADD` | |
| `checked_sub(b)` | primitive | `INT_CHECKED_SUB` | |
| `checked_mul(b)` | primitive | `INT_CHECKED_MUL` | |
| `to_decimal` | primitive | `INT_TO_DECIMAL` | |
| `to_float` | primitive | `INT_TO_FLOAT` | |
| `to_big` | primitive | `INT_TO_BIG` | |
| `to_byte` | primitive | `INT_TO_BYTE` | |
| `to_char` | primitive | `INT_TO_CHAR` | |
| `to_text` | primitive | `INT_TO_TEXT` | |
| `seconds` | primitive | `INT_SECONDS` | `second` resolves to the same primitive |
| `milliseconds` | primitive | `INT_MILLISECONDS` | `millisecond` resolves to the same primitive |
| `minutes` | primitive | `INT_MINUTES` | `minute` resolves to the same primitive |
| `hours` | primitive | `INT_HOURS` | `hour` resolves to the same primitive |
| `days` | primitive | `INT_DAYS` | `day` resolves to the same primitive |
| `bit_and(b)` | primitive | `INT_BIT_AND` | |
| `bit_or(b)` | primitive | `INT_BIT_OR` | |
| `bit_xor(b)` | primitive | `INT_BIT_XOR` | |
| `bit_not` | primitive | `INT_BIT_NOT` | |
| `shl(n)` | primitive | `INT_SHL` | |
| `shr(n)` | primitive | `INT_SHR` | |
| `ushr(n)` | primitive | `INT_USHR` | |
| `microseconds` | primitive | `INT_MICROSECONDS` | |

## BigInt

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `a + b` | primitive | `BIGINT_ADD` | `bytecode.md` 4.4's instructions take immediates, and a `BigInt` is a reference |
| `a - b` | primitive | `BIGINT_SUB` | as for `+` |
| `a * b` | primitive | `BIGINT_MUL` | as for `+` |
| `a / b` | primitive | `BIGINT_DIV` | as for `+` |
| `a % b` | primitive | `BIGINT_REM` | as for `+` |
| `-a` | primitive | `BIGINT_NEG` | as for `+` |
| `a == b`, `a != b` | generic | `equal`, and `not` for `!=` | |
| `a < b`, `a <= b`, `a > b`, `a >= b` | primitive | `BIGINT_COMPARE`, then `eq` on the `Ordering` it gives | as for `+` |
| `abs` | primitive | `BIGINT_ABS` | |
| `min(b)` | primitive | `BIGINT_MIN` | |
| `max(b)` | primitive | `BIGINT_MAX` | |
| `pow(n)` | primitive | `BIGINT_POW` | |
| `floor_div(b)` | primitive | `BIGINT_FLOOR_DIV` | |
| `floor_mod(b)` | primitive | `BIGINT_FLOOR_MOD` | |
| `to_int` | primitive | `BIGINT_TO_INT` | |
| `to_text` | primitive | `BIGINT_TO_TEXT` | |
| `BigInt.parse(text)` | Mo | `lib/big-int.mo` | |

## Byte

`Byte` has no arithmetic (reference 3.2).

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `a == b`, `a != b` | instruction | `eq` at `byte`, and `not` for `!=` | |
| `a < b`, `a <= b`, `a > b`, `a >= b` | instruction | `lt` and `le` at `byte`; `>` and `>=` swap the operands | |
| `to_int` | primitive | `BYTE_TO_INT` | |
| `to_text` | primitive | `BYTE_TO_TEXT` | |

## Decimal

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `a + b`, `a - b`, `a * b` | instruction | `add`, `sub` and `mul` at `decimal` | |
| `a / b`, `a % b` | instruction | `div` and `rem` at `decimal` | |
| `-a` | instruction | `neg` at `decimal` | |
| `a == b`, `a != b` | instruction | `eq` at `decimal`, and `not` for `!=` | |
| `a < b`, `a <= b`, `a > b`, `a >= b` | instruction | `lt` and `le` at `decimal`; `>` and `>=` swap the operands | |
| `abs` | primitive | `DECIMAL_ABS` | |
| `min(b)` | primitive | `DECIMAL_MIN` | |
| `max(b)` | primitive | `DECIMAL_MAX` | |
| `round(places)` | primitive | `DECIMAL_ROUND` | |
| `floor` | primitive | `DECIMAL_FLOOR` | |
| `ceil` | primitive | `DECIMAL_CEIL` | |
| `to_int` | primitive | `DECIMAL_TO_INT` | |
| `to_float` | primitive | `DECIMAL_TO_FLOAT` | |
| `to_fixed(places)` | primitive | `DECIMAL_TO_FIXED` | |
| `to_text` | primitive | `DECIMAL_TO_TEXT` | |

## Float

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `a + b`, `a - b`, `a * b` | instruction | `add`, `sub` and `mul` at `float` | |
| `a / b`, `a % b` | instruction | `div` and `rem` at `float` | |
| `-a` | instruction | `neg` at `float` | |
| `a == b`, `a != b` | instruction | `eq` at `float`, and `not` for `!=`: IEEE 754, so not-a-number equals nothing | |
| `a < b`, `a <= b`, `a > b`, `a >= b` | instruction | `lt` and `le` at `float`; `>` and `>=` swap the operands. IEEE 754 leaves not-a-number unordered, so `sort`, `min` and `max` use `cmp_float` instead, which puts it last | |
| `abs` | primitive | `FLOAT_ABS` | |
| `floor` | primitive | `FLOAT_FLOOR` | |
| `ceil` | primitive | `FLOAT_CEIL` | |
| `round` | primitive | `FLOAT_ROUND` | |
| `sqrt` | primitive | `FLOAT_SQRT` | |
| `nan?` | primitive | `FLOAT_IS_NAN` | |
| `infinite?` | primitive | `FLOAT_IS_INFINITE` | |
| `to_decimal` | primitive | `FLOAT_TO_DECIMAL` | |
| `to_text` | primitive | `FLOAT_TO_TEXT` | |
| `sin` | primitive | `FLOAT_SIN` | |
| `cos` | primitive | `FLOAT_COS` | |
| `tan` | primitive | `FLOAT_TAN` | |
| `asin` | primitive | `FLOAT_ASIN` | |
| `acos` | primitive | `FLOAT_ACOS` | |
| `atan2(x)` | primitive | `FLOAT_ATAN2` | |
| `exp` | primitive | `FLOAT_EXP` | |
| `ln` | primitive | `FLOAT_LN` | |
| `log10` | primitive | `FLOAT_LOG10` | |
| `pow(n)` | primitive | `FLOAT_POW` | |
| `min(b)` | primitive | `FLOAT_MIN` | IEEE-754 minimum (`-0.0 < +0.0`, NaN propagates) |
| `max(b)` | primitive | `FLOAT_MAX` | IEEE-754 maximum (`-0.0 < +0.0`, NaN propagates) |
| `to_int` | primitive | `FLOAT_TO_INT` | finite exact whole numbers in `Int` range |
| `Float.pi` | Mo | `lib/float.mo` | |
| `Float.infinity` | Mo | `lib/float.mo` | |
| `Float.nan` | Mo | `lib/float.mo` | |
| `finite?` | Mo | `lib/float.mo` | |
| `Float.parse(text)` | Mo | `lib/float.mo` | |

## Text

Every operation on text is a primitive (architecture section 7). `lib/text.mo` holds
no functions, only tests that pin what reference section 14 says they do.

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `"… #{x} …"`, interpolation | lowering | each part's text form, as `to_text` gives it, joined from the left with `Text.%concat` (architecture 4.3) | |
| `Text.%concat` | primitive | `TEXT_CONCAT` | lowering's own, for interpolation. It consumes its left side, so a text built from the left reuses its memory, as `append` does |
| `a == b`, `a != b` | generic | `equal`, and `not` for `!=`: equal when their bytes are | |
| `a < b`, `a <= b`, `a > b`, `a >= b` | primitive | `TEXT_COMPARE`, by character code, then `eq` on the `Ordering` it gives | `bytecode.md` 4.4 compares only immediates |
| `byte_count` | primitive | `TEXT_BYTE_COUNT` | |
| `char_count` | primitive | `TEXT_CHAR_COUNT` | |
| `empty?` | primitive | `TEXT_IS_EMPTY` | |
| `chars` | primitive | `TEXT_CHARS` | |
| `bytes` | primitive | `TEXT_BYTES` | |
| `lines` | primitive | `TEXT_LINES` | |
| `words` | primitive | `TEXT_WORDS` | |
| `split(separator)` | primitive | `TEXT_SPLIT` | |
| `trim` | primitive | `TEXT_TRIM` | |
| `trim_start` | primitive | `TEXT_TRIM_START` | |
| `trim_end` | primitive | `TEXT_TRIM_END` | |
| `starts_with?(prefix)` | primitive | `TEXT_STARTS_WITH` | |
| `ends_with?(suffix)` | primitive | `TEXT_ENDS_WITH` | |
| `contains?(part)` | primitive | `TEXT_CONTAINS` | |
| `drop_prefix(prefix)` | primitive | `TEXT_DROP_PREFIX` | |
| `drop_suffix(suffix)` | primitive | `TEXT_DROP_SUFFIX` | |
| `replace(old, new)` | primitive | `TEXT_REPLACE` | |
| `repeat(n)` | primitive | `TEXT_REPEAT` | |
| `pad_left(width)` | primitive | `TEXT_PAD_LEFT` | |
| `pad_right(width)` | primitive | `TEXT_PAD_RIGHT` | |
| `ascii_lowercase` | primitive | `TEXT_ASCII_LOWERCASE` | |
| `ascii_uppercase` | primitive | `TEXT_ASCII_UPPERCASE` | |
| `to_int` | primitive | `TEXT_TO_INT` | |
| `to_big` | primitive | `TEXT_TO_BIG` | |
| `to_decimal` | primitive | `TEXT_TO_DECIMAL` | |
| `to_float` | primitive | `TEXT_TO_FLOAT` | |
| `Text.from_chars(chars)` | primitive | `TEXT_FROM_CHARS` | |
| `to_text` | lowering | the text itself | |
| `Text.%quoted` | primitive | `TEXT_QUOTED` | lowering's own: inside another value's text form, a text is quoted and escaped as in code (reference 9.2) |
| `Text.%structural` | primitive | `TEXT_STRUCTURAL`: the VM's structural text form of a value of any type (`bytecode.md` 8) | lowering's own: `fail` gives both sides of a failed `==` or the value that didn't match a failed `is` (architecture 4.3), and those may have no `Text` ability, as `Bytes` and functions don't, or a `to_text` of their own that stops |
| `find(needle)` | primitive | `TEXT_FIND` | |
| `rfind(needle)` | primitive | `TEXT_RFIND` | |
| `split_once(separator)` | primitive | `TEXT_SPLIT_ONCE` | |
| `rsplit_once(separator)` | primitive | `TEXT_RSPLIT_ONCE` | |
| `slice(from, to)` | primitive | `TEXT_SLICE` | |
| `Text.pad_left_with`, `pad_right_with` | Mo | `lib/text.mo` | counts scalar values and repeats a supplied character |

## Char

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `a == b`, `a != b` | instruction | `eq` at `char`, and `not` for `!=` | |
| `a < b`, `a <= b`, `a > b`, `a >= b` | instruction | `lt` and `le` at `char`, by character code; `>` and `>=` swap the operands | |
| `code` | primitive | `CHAR_CODE` | |
| `ascii_digit?` | primitive | `CHAR_IS_ASCII_DIGIT` | |
| `ascii_letter?` | primitive | `CHAR_IS_ASCII_LETTER` | |
| `ascii_white_space?` | primitive | `CHAR_IS_ASCII_WHITE_SPACE` | |
| `ascii_lowercase` | primitive | `CHAR_ASCII_LOWERCASE` | |
| `ascii_uppercase` | primitive | `CHAR_ASCII_UPPERCASE` | |
| `to_text` | primitive | `CHAR_TO_TEXT` | |
| `Char.%quoted` | primitive | `CHAR_QUOTED` | lowering's own: inside another value's text form, a character is quoted and escaped as in code (reference 9.2) |

## Bytes

`Bytes` has no `Text` ability, so it has no `to_text` (reference 9.2).

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `a == b`, `a != b` | generic | `equal`, and `not` for `!=` | |
| `a < b`, `a <= b`, `a > b`, `a >= b` | primitive | `BYTES_COMPARE`, byte by byte, then `eq` on the `Ordering` it gives | `bytecode.md` 4.4 compares only immediates |
| `size` | primitive | `BYTES_SIZE` | |
| `get(i)` | primitive | `BYTES_GET` | |
| `decode_utf8` | primitive | `BYTES_DECODE_UTF8` | |
| `slice(from, to)` | primitive | `BYTES_SLICE` | a copy: `Bytes` has no window onto another value's bytes, and the HTTP client's reader cuts at most a few times for each receive |
| `Bytes.join(parts)` | primitive | `BYTES_JOIN` | concatenates byte sequences in input order |
| `to_hex` | primitive | `BYTES_TO_HEX` | lowercase RFC 4648 base16 encoding without per-byte allocation |
| `Bytes.from_hex(text)` | primitive | `BYTES_FROM_HEX` | accepts ASCII hex (upper or lower), rejects odd length or non-hex |
| `to_base64url` | primitive | `BYTES_TO_BASE64URL` | RFC 4648 §5 unpadded URL-safe base64 encoding |
| `Bytes.from_base64url(text)` | primitive | `BYTES_FROM_BASE64URL` | strict RFC 4648 §5 unpadded decoding: rejects invalid chars, `len % 4 == 1`, and non-zero trailing pad bits |
| `Bytes.empty` | primitive | `BYTES_EMPTY` | zero-byte constant, avoiding an empty list conversion |
| `Bytes.zeroed(count)` | primitive | `BYTES_ZEROED` | zero-filled buffer of length `count` (`0..MO_LIMIT_FILE_IO_BYTES`), allocated once |
| `Bytes.from_list(bytes)` | primitive | `BYTES_FROM_LIST` | packs a `List(Byte)` into contiguous `Bytes` in one pass |
| `to_list` | primitive | `BYTES_TO_LIST` | unpacks `Bytes` into `List(Byte)` in byte order |
| `Bytes.from_u16_be(n)` | primitive | `BYTES_FROM_U16_BE` | 2-byte big-endian unsigned integer (`0..65535`); out of range is a bug |
| `Bytes.from_u32_be(n)` | primitive | `BYTES_FROM_U32_BE` | 4-byte big-endian unsigned integer (`0..4294967295`); out of range is a bug |
| `Bytes.from_i64_be(n)` | primitive | `BYTES_FROM_I64_BE` | 8-byte big-endian two's-complement signed 64-bit integer |
| `u16_be_at(offset)` | primitive | `BYTES_U16_BE_AT` | reads 2 big-endian bytes as unsigned `Int` (`0..65535`), or `None` out of bounds |
| `u32_be_at(offset)` | primitive | `BYTES_U32_BE_AT` | reads 4 big-endian bytes as unsigned `Int` (`0..4294967295`), or `None` out of bounds |
| `i64_be_at(offset)` | primitive | `BYTES_I64_BE_AT` | reads 8 big-endian bytes as signed 64-bit `Int`, or `None` out of bounds |
| `empty?` | primitive | `BYTES_IS_EMPTY` | `true` iff `size == 0`, matching `Text.empty?`, `List.empty?`, `Map.empty?`, and `Set.empty?` |
| `compare_slice_at(offset, len, other)` | primitive | `BYTES_COMPARE_SLICE_AT` | zero-allocation unsigned lexicographic `memcmp` of a slice against `other`, or `None` out of bounds |
| `push(byte)` | primitive | `BYTES_PUSH` | Appends one byte |
| `concat(other)` | primitive | `BYTES_CONCAT` | |
| `find(needle, from)` | primitive | `BYTES_FIND` | |
| `from_u16_le` | primitive | `BYTES_FROM_U16_LE` | |
| `from_u32_le` | primitive | `BYTES_FROM_U32_LE` | |
| `from_i64_le` | primitive | `BYTES_FROM_I64_LE` | |
| `u16_le_at(index)` | primitive | `BYTES_U16_LE_AT` | |
| `u32_le_at(index)` | primitive | `BYTES_U32_LE_AT` | |
| `i64_le_at(index)` | primitive | `BYTES_I64_LE_AT` | |
| `from_f32_be` | primitive | `BYTES_FROM_F32_BE` | |
| `from_f32_le` | primitive | `BYTES_FROM_F32_LE` | |
| `from_f64_be` | primitive | `BYTES_FROM_F64_BE` | |
| `from_f64_le` | primitive | `BYTES_FROM_F64_LE` | |
| `f32_be_at(index)` | primitive | `BYTES_F32_BE_AT` | |
| `f32_le_at(index)` | primitive | `BYTES_F32_LE_AT` | |
| `f64_be_at(index)` | primitive | `BYTES_F64_BE_AT` | |
| `f64_le_at(index)` | primitive | `BYTES_F64_LE_AT` | |
| `Bytes.contains?`, `starts_with?`, `ends_with?` | Mo | `lib/bytes.mo` | search and compare raw bytes |

## BytesBuilder

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| all functions | Mo | `lib/bytes-builder.mo` | mutation is in place when the builder is uniquely owned |

## Unit

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `a == b`, `a != b` | generic | `equal`, and `not` for `!=` | `bytecode.md` 4.4's `eq` doesn't take `unit` |
| `a < b`, `a <= b`, `a > b`, `a >= b` | lowering | `false` for `<` and `>`, and `true` for `<=` and `>=`, once both sides are computed: the one value is equal to itself | |
| `to_text` | lowering | `"Unit"` | |

## Tuples

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `pair.0`, `pair.1` | instruction | `field` | |
| `a == b`, `a != b` | generic | `equal`, and `not` for `!=` | |
| `a < b`, `a <= b`, `a > b`, `a >= b` | lowering | the generated `compare`, part by part from the left, then `eq` on its `Ordering` | |
| `to_text` | lowering | generated: `(1, true)` | |

## List(T)

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `[a, b, c]`, and `[]` | lowering | `List.%empty`, then `append` for each element, from the left | a primitive for the whole literal would take any number of parameters, which no signature in `prims.def` can say |
| `List.%empty` | primitive | `LIST_EMPTY` | lowering's own: `[]`, and the start of every list literal. With `append` on a list with one holder, a literal costs what one allocation would |
| `for x in items` | lowering | a join point that reads positions from 0 with `get` until it gives `None` | |
| `a == b`, `a != b` | generic | `equal`, and `not` for `!=` | |
| `a < b`, `a <= b`, `a > b`, `a >= b` | lowering | the generated `compare`, element by element, then `eq` on its `Ordering` | |
| `to_text` | lowering | generated: `[1, 2]` | |
| `size` | primitive | `LIST_SIZE` | |
| `empty?` | primitive | `LIST_IS_EMPTY` | |
| `get(i)` | primitive | `LIST_GET` | |
| `first` | primitive | `LIST_FIRST` | |
| `last` | primitive | `LIST_LAST` | |
| `append(x)` | primitive | `LIST_APPEND` | |
| `prepend(x)` | primitive | `LIST_PREPEND` | |
| `concat(other)` | primitive | `LIST_CONCAT` | |
| `reverse` | primitive | `LIST_REVERSE` | |
| `take(n)` | primitive | `LIST_TAKE` | |
| `drop(n)` | primitive | `LIST_DROP` | |
| `set(i, x)` | primitive | `LIST_SET` | |
| `remove_at(i)` | primitive | `LIST_REMOVE_AT` | |
| `map(f)` | Mo | `lib/list.mo` | takes a function |
| `filter(pred)` | Mo | `lib/list.mo` | takes a function |
| `filter_map(f)` | Mo | `lib/list.mo` | takes a function |
| `flat_map(f)` | Mo | `lib/list.mo` | takes a function |
| `reduce(start, f)` | Mo | `lib/list.mo` | takes a function |
| `find(pred)` | Mo | `lib/list.mo` | takes a function |
| `any?(pred)` | Mo | `lib/list.mo` | takes a function |
| `all?(pred)` | Mo | `lib/list.mo` | takes a function |
| `count(pred)` | Mo | `lib/list.mo` | takes a function |
| `enumerate` | primitive | `LIST_ENUMERATE` | a basic list operation; it allocates its list once |
| `zip(other)` | primitive | `LIST_ZIP` | a basic list operation; it allocates its list once |
| `sort_by(key)` | Mo | `lib/list.mo` | takes a function |
| `sort_by_desc(key)` | Mo | `lib/list.mo` | takes a function |
| `contains?(x)` | primitive | `LIST_CONTAINS` | needs only the VM's equality |
| `sort` | Mo | `lib/list.mo` | needs `compare`, which is Mo code for most types; a merge sort is n log n and stable (reference 13.3) |
| `min` | Mo | `lib/list.mo` | needs `compare`, as `sort` does |
| `max` | Mo | `lib/list.mo` | needs `compare`, as `sort` does |
| `unique` | primitive | `LIST_UNIQUE` | needs only the VM's equality and hashing |
| `to_set` | primitive | `LIST_TO_SET` | needs only the VM's equality and hashing |
| `group_by(key)` | Mo | `lib/list.mo` | takes a function |
| `sum` | primitive | `LIST_SUM` | Mo can't write the zero of a type parameter, since a literal's type is a concrete type (reference 3.3); the VM has the addition of all four `Number` types |
| `join(separator)` | primitive | `LIST_JOIN` | a text operation |
| `to_map` | primitive | `LIST_TO_MAP` | a later value wins, so it is not the map literal's primitive (architecture 4.3) |
| `List.try_map`, `partition`, `find_index`, `find_map`, `take_while`, `drop_while`, `slice`, `chunks`, `windows`, `pop_first`, `pop_last` | Mo | `lib/list.mo` | end removals use `List.take` and `List.drop` on the underlying deque |

## Map(K, V)

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `{k: v, …}`, and `{}` | lowering | every key and value, computed from the left; then `Map.%empty`, and `Map.%literal_insert` for each entry in order | as for a list literal: architecture 4.3's one primitive that builds the map from all its entries would take any number of parameters. Building it entry by entry, after computing them all, stops on the same literals at the same point |
| `Map.%empty` | primitive | `MAP_EMPTY` | lowering's own: `{}`, and the start of every map literal |
| `Map.%literal_insert` | primitive | `MAP_LITERAL_INSERT` | lowering's own: unlike `set`, it stops when its key is already there |
| `for (k, v) in m` | lowering | a loop over `entries`, as over a list | |
| `a == b`, `a != b` | generic | `equal`, and `not` for `!=`: the same entries, in any order | |
| `to_text` | lowering | generated: `{"a": 1}` | |
| `size` | primitive | `MAP_SIZE` | |
| `empty?` | primitive | `MAP_IS_EMPTY` | |
| `get(key)` | primitive | `MAP_GET` | |
| `has?(key)` | primitive | `MAP_HAS` | |
| `set(key, value)` | primitive | `MAP_SET` | |
| `remove(key)` | primitive | `MAP_REMOVE` | |
| `update(key, default, f)` | Mo | `lib/map.mo` | takes a function |
| `keys` | primitive | `MAP_KEYS` | |
| `values` | primitive | `MAP_VALUES` | |
| `entries` | primitive | `MAP_ENTRIES` | |
| `take(key)` | primitive | `MAP_TAKE` | |
| `Map.contains?`, `merge`, `merge_with`, `map_values`, `filter`, `filter_map`, `any?`, `all?` | Mo | `lib/map.mo` | direct map iteration |

## Set(T)

`lib/set.mo` tests these operations, `List.to_set`, insertion order, equality, hashing and text forms
against reference sections 3.8, 9.2 and 14. It has no functions; the operations stay primitives.

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `Set.empty` | primitive | `SET_EMPTY` | a constant, so its signature in `prims.def` is just its type |
| `for x in s` | lowering | a loop over `to_list`, as over a list | |
| `a == b`, `a != b` | generic | `equal`, and `not` for `!=`: the same members, in any order | |
| `to_text` | lowering | generated: `[1, 2].to_set` | |
| `size` | primitive | `SET_SIZE` | |
| `empty?` | primitive | `SET_IS_EMPTY` | |
| `has?(x)` | primitive | `SET_HAS` | |
| `add(x)` | primitive | `SET_ADD` | |
| `remove(x)` | primitive | `SET_REMOVE` | |
| `union(other)` | primitive | `SET_UNION` | a basic set operation, which needs only the VM's equality and hashing |
| `intersection(other)` | primitive | `SET_INTERSECTION` | as for `union` |
| `difference(other)` | primitive | `SET_DIFFERENCE` | as for `union` |
| `to_list` | primitive | `SET_TO_LIST` | |
| `Set.contains?`, `subset?`, `disjoint?`, `symmetric_difference`, `filter`, `map`, `any?`, `all?` | Mo | `lib/set.mo` | direct set iteration |

## Range

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `a..b` | instruction | `make_range` | |
| `for i in r` | lowering | a join point that counts from `range_start` while below `range_end`, so the counter never overflows (architecture 4.3) | |
| `a == b`, `a != b` | generic | `equal`, and `not` for `!=`: equal when their ends are | `bytecode.md` 4.4's `eq` doesn't take `range` |
| `to_text` | lowering | `0..3`: the ends' `to_text`, from `range_start` and `range_end`, joined with `Text.%concat` | |
| `to_list` | primitive | `RANGE_TO_LIST` | a conversion; it allocates its list once |
| `contains?(n)` | primitive | `RANGE_CONTAINS` | Mo code can't read a range's ends |

## Time

Every operation on times and durations is an instruction or a primitive: Mo code can
neither build a `Time` from its parts nor read them. `lib/time.mo` holds no functions, only
tests that pin what reference sections 3.9 and 14 say they do, with `Clock.fixed`'s.

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `t + d`, `t - d`, with a `Duration` | instruction | `add_time` and `sub_time` | |
| `t - u`, two times | instruction | `diff_time`, which gives a `Duration` | |
| `a == b`, `a != b` | instruction | `eq` at `time`, and `not` for `!=` | |
| `a < b`, `a <= b`, `a > b`, `a >= b` | instruction | `lt` and `le` at `time`; `>` and `>=` swap the operands | |
| `checked_add(d)` | primitive | `TIME_CHECKED_ADD` | |
| `to_text` | primitive | `TIME_TO_TEXT` | |
| `Time.parse(text)` | primitive | `TIME_PARSE` | |
| `unix_micros` | primitive | `TIME_UNIX_MICROS` | |
| `from_unix_micros` | primitive | `TIME_FROM_UNIX_MICROS` | |

## Duration

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `a + b`, `a - b` | instruction | `add` and `sub` at `duration` | |
| `d * n`, with an `Int` | instruction | `scale_duration` | |
| `-d` | instruction | `neg` at `duration` | |
| `a == b`, `a != b` | instruction | `eq` at `duration`, and `not` for `!=` | |
| `a < b`, `a <= b`, `a > b`, `a >= b` | instruction | `lt` and `le` at `duration`; `>` and `>=` swap the operands | |
| `in_milliseconds` | primitive | `DURATION_IN_MILLISECONDS` | |
| `in_seconds` | primitive | `DURATION_IN_SECONDS` | |
| `to_text` | primitive | `DURATION_TO_TEXT` | |
| `in_microseconds` | primitive | `DURATION_IN_MICROSECONDS` | |

## Records and choice types

This includes the library's own choice types, `Option`, `Result`, `Ordering`
and `FileError`, whose cases are always in scope (reference 10.5).

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `Point(x: 1, y: 2)`, `Some(3)` | instruction | `construct` or `make_case` | |
| `point.x`, and `case` | instruction | `field`; `switch` and `case_field` | |
| `a == b`, `a != b` | generic | `equal`, and `not` for `!=`; a choice type whose cases have no fields, such as `Ordering`, is an immediate, compared with `eq` | |
| `a < b`, `a <= b`, `a > b`, `a >= b` | lowering | the type's own `compare`, or the generated one: fields in declaration order, cases in declaration order; then `eq` on its `Ordering` | |
| `to_text` | lowering | the type's own `to_text`, or the generated one: `Point(x: 1.5, y: 2)`, `Some(3)` | |

## Option(T)

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `x or default` | lowering | a `case`: `Some(v)` gives `v`, and `None` computes `default` (architecture 4.3) | `default` is computed only for `None` (reference 13.1), which no function can do |
| `try x` | lowering | a `case` that returns `None` from the function | |
| `or_fail(e)` | Mo | `lib/option.mo` | Mo expresses it as one `case` |
| `map(f)` | Mo | `lib/option.mo` | takes a function |
| `Option.and_then`, `or_else`, `filter`, `some?`, `none?`, `flatten`, `zip`, `to_result` | Mo | `lib/option.mo` | dispatch on the option case |

## Result(T, E)

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `try x` | lowering | a `case` that returns the `Error` from the function, wrapped in its failure type where reference 8.3 says (architecture 4.3) | |
| `map(f)` | Mo | `lib/result.mo` | takes a function |
| `map_error(f)` | Mo | `lib/result.mo` | takes a function |
| `Result.and_then`, `or_else`, `unwrap_or`, `ok?`, `error?`, `ok`, `error` | Mo | `lib/result.mo` | dispatch on the result case |

## Args

Capabilities have no abilities (reference 11.4): no `==`, no order and no text
form. Their operations are host operations, and the fakes are made only in
spec code (reference 12.4).

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `list` | host | `ARGS_LIST` | |
| `Args.of(list)` | host | `ARGS_OF` | a fake, for spec code only (reference 12.4) |

## Env

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `to_map` | host | `ENV_TO_MAP` | returns the capability map with sensitive names masked in recorded results |
| `get(name)` | host | `ENV_GET` | |
| `Env.of(map)` | host | `ENV_OF` | a fake, for spec code only (reference 12.4) |

## Console

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `write(text)` | host | `CONSOLE_WRITE` | writes text directly to stdout |
| `write_error(text)` | host | `CONSOLE_WRITE_ERROR` | writes text directly to stderr |
| `flush` | host | `CONSOLE_FLUSH` | flushes both output streams |
| `read_bytes(count)` | host | `CONSOLE_READ_BYTES` | reads up to count bytes from the same buffered input as read_line |
| `write_bytes(bytes)` | host | `CONSOLE_WRITE_BYTES` | writes bytes directly to stdout |
| `isatty?` | host | `CONSOLE_ISATTY` | reports whether stdin is a terminal |
| `Console.fake_bytes(input)` | host | `CONSOLE_FAKE_BYTES` | spec-only byte input |
| `written_bytes` | host | `CONSOLE_WRITTEN_BYTES` | spec-only observation of stdout bytes |
| `print(text)` | host | `CONSOLE_PRINT` | |
| `error(text)` | host | `CONSOLE_ERROR` | |
| `read_line` | host | `CONSOLE_READ_LINE` | |
| `printed` | host | `CONSOLE_PRINTED` | spec code only (reference 12.4) |
| `printed_errors` | host | `CONSOLE_PRINTED_ERRORS` | spec code only (reference 12.4) |
| `Console.fake()` | host | `CONSOLE_FAKE` | a fake, for spec code only (reference 12.4) |
| `Console.fake_input(lines)` | host | `CONSOLE_FAKE_INPUT` | a fake, for spec code only (reference 12.4) |

## Files

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `read_text(path)` | host | `FILES_READ_TEXT` | |
| `read_bytes(path)` | host | `FILES_READ_BYTES` | |
| `write_text(path, text)` | host | `FILES_WRITE_TEXT` | |
| `append_text(path, text)` | host | `FILES_APPEND_TEXT` | |
| `remove(path)` | host | `FILES_REMOVE` | |
| `make_folder(folder)` | host | `FILES_MAKE_FOLDER` | |
| `list(folder)` | host | `FILES_LIST` | |
| `entries(folder)` | host | `FILES_ENTRIES` | |
| `walk(folder)` | Mo | `lib/files.mo` | `ReadFiles`'s `walk` on `read_only` |
| `exists?(path)` | host | `FILES_EXISTS` | |
| `within(folder)` | host | `FILES_WITHIN` | |
| `read_only` | host | `FILES_READ_ONLY` | |
| `write_bytes(path, data)` | host | `FILES_WRITE_BYTES` | whole-file binary write with strict no-symlink confinement and parent-dir sync on create |
| `rename(from, to)` | host | `FILES_RENAME` | atomic `renameat` within the capability's folder with strict confinement and parent-dir sync |
| `open(path)` | host | `FILES_OPEN` | opens or creates a confined `Files.File` handle for random-access binary I/O |
| `read_at(offset, count)` | host | `FILES_READ_AT` | positional read on `Files.File` (`pread` loop on real files), capped at `MO_LIMIT_FILE_IO_BYTES` |
| `write_at(offset, data)` | host | `FILES_WRITE_AT` | positional write on `Files.File` (`pwrite` loop on real files), zero-extending past EOF |
| `size` | host | `FILES_SIZE` | current byte length of an open `Files.File` |
| `truncate(size)` | host | `FILES_TRUNCATE` | resizes an open `Files.File` (truncating or zero-extending); refused with `NotAllowed` on read-only handles |
| `sync` | host | `FILES_SYNC` | flushes `Files.File` data to durable storage (`F_FULLFSYNC` with `fsync` fallback on macOS, `fsync` on Linux); refused with `NotAllowed` on read-only handles |
| `lock_shared` | host | `FILES_LOCK_SHARED` | acquires a blocking BSD `flock` shared lock on an open `Files.File` (in-memory fake returns `Failed` instead of deadlocking if another handle holds an exclusive lock) |
| `lock_exclusive` | host | `FILES_LOCK_EXCLUSIVE` | acquires a blocking BSD `flock` exclusive lock on a writable `Files.File`; refused with `NotAllowed` on read-only handles |
| `unlock` | host | `FILES_UNLOCK` | releases any BSD `flock` lock held by the `Files.File` handle (succeeds on unlocked handles; dropping the handle also releases locks automatically) |
| `Files.in_memory(files)` | host | `FILES_IN_MEMORY` | a fake, for spec code only (reference 12.4); stores raw bytes so binary and `Files.File` ops match real files |
| `Files.crash(files, seed)` | host | `FILES_CRASH` | spec-only deterministic power-loss crash of an in-memory fake: synced bytes survive, unsynced writes drop or tear per 512-byte sector by `seed` |
| `in_memory_bytes` | host | `FILES_IN_MEMORY_BYTES` | |
| `stat_raw` | host | `FILES_STAT_RAW` | |
| `remove_folder` | host | `FILES_REMOVE_FOLDER` | |
| `remove_all` | host | `FILES_REMOVE_ALL` | |
| `temp_folder` | host | `FILES_TEMP_FOLDER` | |

## ReadFiles

`ReadFiles` is a capability type of its own (`bytecode.md` 2.1), so its
operations have lines of their own in `hostops.def`. The host runs them with
the same code as `Files`'s, on a handle marked read-only (`bytecode.md` 7).

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `read_text(path)` | host | `READFILES_READ_TEXT` | |
| `read_bytes(path)` | host | `READFILES_READ_BYTES` | |
| `open(path)` | host | `READFILES_OPEN` | opens an existing confined regular file read-only (`Files.File` with host-enforced read-only attenuation) |
| `list(folder)` | host | `READFILES_LIST` | |
| `entries(folder)` | host | `READFILES_ENTRIES` | |
| `walk(folder)` | Mo | `lib/read-files.mo` | written over `entries` one folder at a time, entering folders by path rather than with `within`, so it holds no folder open (D232) |
| `exists?(path)` | host | `READFILES_EXISTS` | |
| `within(folder)` | host | `READFILES_WITHIN` | |
| `stat_raw` | host | `READFILES_STAT_RAW` | |

## FileError

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `NotFound(path: p)`, and the other cases | instruction | `make_case`; `switch` and `case_field` | |
| `a == b`, `a != b` | generic | `equal`, and `not` for `!=` | |
| `to_text` | Mo | `lib/file-error.mo` | a type's own `to_text` is an ordinary function in its module (reference 9.2), and Mo expresses this one as one `case` |

## Entry and EntryKind

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `Entry(name: n, kind: k)`, and `EntryKind`'s cases | instruction | `construct` and `make_case`; `field` and `switch` | |
| `a == b`, `a != b` | generic | `equal`, and `not` for `!=` | |

## Network

Both real and fake network capabilities live in `crates/mo-host/` (with TLS 1.2+ via `rustls`).

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `connect_unix(files, path, within)` | host | `NETWORK_CONNECT_UNIX` | Linux socket path confined inside the Files capability |
| `connect(host, port, within)` | host | `NETWORK_CONNECT` | |
| `connect_secure(host, port, within)` | host | `NETWORK_CONNECT_SECURE` | |
| `allow_hosts(hosts)` | host | `NETWORK_ALLOW_HOSTS` | |
| `authorize_relay_raw(directive)` | host | `NETWORK_AUTHORIZE_RELAY_RAW` | approves the exact serialized SSE relay directive for this request if its URL matches the capability's host rules |
| `Network.fake(peers)` | host | `NETWORK_FAKE` | a fake, for spec code only (reference 12.4) |
| `Network.with_chaos(network, seed, rate_percent)` | host | `NETWORK_WITH_CHAOS` | spec-only deterministic fault injection (errors, truncated reads) over a fake network |
| `Network.fake_scripted_raw(scripts)` | host | `NETWORK_FAKE_SCRIPTED` | builds a scripted fake `Network` with per-target `(method, url_prefix)` reply/fault queues |
| `Network.recorded_calls_raw(net)` | host | `NETWORK_RECORDED_CALLS` | returns recorded `(method, url, headers, body)` tuples for a fake `Network` |
| `Network.fake_scripted(scripts)` | lowering | `crates/mo-lower/src/applications.rs`, `lib/network.mo` | encodes `Network.FakeReply` scripts and calls `NETWORK_FAKE_SCRIPTED` in spec code |
| `Network.recorded_calls(net)` | lowering | `crates/mo-lower/src/applications.rs`, `lib/network.mo` | calls `NETWORK_RECORDED_CALLS` in spec code and maps tuples to `Network.RecordedCall` |

## Connection

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `set_timeouts(idle, total)` | host | `CONNECTION_SET_TIMEOUTS` | sets an idle timeout and an optional total deadline |
| `recycle` | host | `CONNECTION_RECYCLE` | returns a clean connection to its capability pool |
| `websocket_key_raw` | host | `CONNECTION_WEBSOCKET_KEY_RAW` | handshake key and expected accept value |
| `websocket_frame_raw(opcode, payload)` | host | `CONNECTION_WEBSOCKET_FRAME_RAW` | client frame with a fresh mask |
| `websocket_step_raw(bytes)` | host | `CONNECTION_WEBSOCKET_STEP_RAW` | decodes the next complete client-side message or control event |
| `send(bytes)` | host | `CONNECTION_SEND` | |
| `receive(most)` | host | `CONNECTION_RECEIVE` | |

## NetworkError

`NetworkError` has no `to_text` of its own, so its text form is the one
generated for every type with `Text` (the first table).

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `Network.Refused(host: h, port: p)`, and the other cases | instruction | `make_case`; `switch` and `case_field` | |
| `a == b`, `a != b` | generic | `equal`, and `not` for `!=` | |

## Sqlite

Real databases use `crates/mo-host/` with bundled SQLite (`rusqlite`) inside the program's
starting folder; the fake keeps each database as serialized bytes in memory.

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `open(path)` | host | `SQLITE_OPEN` | |
| `Sqlite.fake()` | host | `SQLITE_FAKE` | a fake, for spec code only (reference 12.4) |
| `Sqlite.with_chaos(sqlite, seed, rate_percent)` | host | `SQLITE_WITH_CHAOS` | spec-only deterministic `Busy`/`IoError` injection over a fake database hub |
| `Sqlite.in_memory()` | lowering | `crates/mo-lower/src/applications.rs` | spec-only alias for `Sqlite.fake()`, matching `Files.in_memory` |
| `run(statement, values)` | host | `SQLITE_RUN` | |
| `query(statement, values)` | host | `SQLITE_QUERY` | |
| `execute_raw(statement, values)` | host | `SQLITE_EXECUTE_RAW` | returns `(changes, last_insert_rowid)` from `sqlite3_total_changes64` delta and `sqlite3_last_insert_rowid` |
| `execute(statement, values)` | Mo | `lib/sqlite.mo` | wraps `SQLITE_EXECUTE_RAW` in `Sqlite.ExecResult` |
| `stats_raw` | host | `SQLITE_STATS_RAW` | returns `(query_count, exec_count, statements)` recorded on a fake or in-memory test database |
| `reset_stats_raw` | host | `SQLITE_RESET_STATS_RAW` | clears the statement counts and templates recorded on a fake or in-memory test database |
| `stats()` | Mo | `lib/sqlite.mo` | wraps `SQLITE_STATS_RAW` into `Sqlite.QueryStats` for N+1 query budget assertions |
| `reset_stats()` | Mo | `lib/sqlite.mo` | clears fake `Sqlite.QueryStats` counters and statements |
| `Sqlite.transaction(db, work, on_sql)` | Mo | `lib/sqlite.mo` | runs `BEGIN IMMEDIATE`, commits on `Ok`, rolls back on `Error` |
| `Sqlite.transaction_with(db, ctx, work, on_sql)` | Mo | `lib/sqlite.mo` | context-passing transaction helper forwarding `ctx` to `work(tx, ctx)` |
| `Sqlite.decode(rows)` | lowering | `crates/mo-lower/src/abilities.rs`, `lib/sqlite.mo` | compiler-derived struct row decoder with column-name matching and cell validation |
| `Sqlite.decode_one(rows)` | lowering | `crates/mo-lower/src/abilities.rs`, `lib/sqlite.mo` | single-row variant returning `ExpectedOneRow` when `rows.rows.size != 1` |
| `Sqlite.decode_optional(rows)` | lowering | `crates/mo-lower/src/abilities.rs`, `lib/sqlite.mo` | optional-row variant (`0` -> `None`, `1` -> `Some`, `>1` -> `ExpectedOneRow`) |
| `SqliteDecodeError.to_text` | Mo | `lib/sqlite.mo` | |
| `exec_batch(statement)` | host | `SQLITE_EXEC_BATCH` | several statements in one batch, without result rows |

## Command

`Command` (`use Command`) runs confined child processes in `crates/mo-host/src/command.rs`
(applying Landlock filesystem scoping and seccomp filtering on Linux) and decodes structured
results in `lib/command.mo`.

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `with_env_raw(variables)` | host | `COMMAND_WITH_ENV` | sets an explicit filtered environment |
| `allow_workspace_paths_raw(paths)` | host | `COMMAND_ALLOW_WORKSPACE_PATHS_RAW` | adds confined workspace path grants |
| `allow_read_path_raw(files, path)` | host | `COMMAND_ALLOW_READ_PATH_RAW` | adds a read-only grant from ReadFiles |
| `run_stdin_raw(program, args, bytes, within)` | host | `COMMAND_RUN_STDIN_RAW` | supervises binary stdin and both output streams together |
| `spawn_stdin_raw(program, args, bytes)` | host | `COMMAND_SPAWN_STDIN_RAW` | starts a supervised process with open stdin |
| `write_stdin_raw(bytes, within)` | host | `COMMAND_PROCESS_WRITE_STDIN_RAW` | returns the number of bytes delivered during the deadline |
| `close_stdin_raw` | host | `COMMAND_PROCESS_CLOSE_STDIN_RAW` | closes a process stdin pipe |
| `run_raw(program, args, within)` | host | `COMMAND_RUN_RAW` | spawns `program` inside the capability's folder with monotonic deadline and 4 MiB pipe cap, or looks up a `Command.fake` exchange |
| `within(folder)` | host | `COMMAND_WITHIN` | narrows the working folder with `mo_host_resolve` (`RESOLVE_BENEATH`), poisoning escapes |
| `allow_programs(programs)` | host | `COMMAND_ALLOW_PROGRAMS` | intersects allowed program basenames so authority only narrows |
| `allow_loopback(net)` | host | `COMMAND_ALLOW_LOOPBACK` | opts child confinement into loopback TCP using `net` (requires loopback-permitting `Network`; blocks `socket(AF_UNIX)`, UDP, and non-loopback-listening ports; `NetPort` rules filter by port rather than IP) |
| `spawn_raw(program, args)` | host | `COMMAND_SPAWN_RAW` | spawns a supervised `Command.Process` child inside the capability's folder, or looks up a `Command.fake` exchange |
| `pid` | host | `COMMAND_PROCESS_PID` | returns the OS PID (or deterministic fake PID) of a `Command.Process` |
| `alive?` | host | `COMMAND_PROCESS_ALIVE` | checks whether a `Command.Process` is still running without losing its exit status |
| `kill_raw` | host | `COMMAND_PROCESS_KILL_RAW` | terminates a `Command.Process` process group and reaps the child |
| `wait_raw(within)` | host | `COMMAND_PROCESS_WAIT_RAW` | waits up to `within` for a `Command.Process` to exit and returns `(status, stdout, stderr)` |
| `poll_output_raw(max_bytes)` | host | `COMMAND_PROCESS_POLL_RAW` | drains up to `max_bytes` from stdout/stderr of a running or exited `Command.Process` and returns `(stdout, stderr, eof, status)` |
| `Command.fake(replies)` | host | `COMMAND_FAKE` | a fake, for spec code only (reference 12.4) |
| `run(program, args, within)` | Mo | `lib/command.mo` | decodes UTF-8 `stdout`/`stderr` into `Output` and maps error tags into `CommandError` |
| `spawn(program, args)` | Mo | `lib/command.mo` | spawns a supervised `Command.Process` and maps error tags into `CommandError` |
| `kill()` | Mo | `lib/command.mo` | terminates a `Command.Process` and maps error tags into `CommandError` |
| `wait(within)` | Mo | `lib/command.mo` | waits for a `Command.Process` and decodes UTF-8 `stdout`/`stderr` into `Output` |
| `poll_output(max_bytes)` | Mo | `lib/command.mo` | reads the next unread stdout/stderr `Chunk` and `eof`/`status` from a `Command.Process` without blocking on exit |
| `Command.spec(program, args)` | Mo | `lib/command.mo` | starts a `Spec` at the capability's root folder |
| `in_folder(folder)` | Mo | `lib/command.mo` | narrows a `Spec` to a relative subfolder |
| `with_stdin`, `run_spec`, `spawn_spec` | Mo | `lib/command.mo` | supplies binary input to a command specification |
| `with_env`, `allow_workspace_paths`, `allow_read_path`, `write_stdin`, `close_stdin` | Mo | `lib/command.mo` | converts native errors into CommandError |
| `Command.output(status, stdout, stderr)` | Mo | `lib/command.mo` | builds an `Output` |
| `Command.ok_output(stdout)` | Mo | `lib/command.mo` | builds a zero-exit `Output` with empty `stderr` |
| `ok?` | Mo | `lib/command.mo` | whether `status == 0` |
| `Command.replies(exchanges)` | Mo | `lib/command.mo` | encodes `(Spec, Output)` pairs into the length-prefixed `Map(Bytes, Bytes)` table `Command.fake` reads |

## Json

`Json` (`use Json`) pairs two pure-Rust RFC 8259 codec primitives in
`crates/mo-prim/src/json.rs` (`Json.quote_raw` and `Json.parse_raw`) with the
typed `Json`, `JsonNumber`, `JsonError` and `JsonProblem` wrappers in `lib/json.mo`.

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `Json.quote_raw(text)` | primitive | `JSON_QUOTE_RAW` | single-pass RFC 8259 string quoting and escaping without per-character Mo bytecode |
| `Json.parse_raw(text)` | primitive | `JSON_PARSE_RAW` | iterative pure-Rust RFC 8259 parser returning flat pre-order `(tags, texts)` tokens or 1-based `(line, col, kind, detail)` syntax errors |
| `Json.parse(text)` | Mo | `lib/json.mo` | wraps `Json.parse_raw`, materializing `Json` values and typed `JsonError` / `JsonProblem` results |
| `json.to_text`, `json.pretty` | Mo | `lib/json.mo` | single-accumulator formatting backed by `Json.quote_raw` and one `List.join` |
| `json.get(key)`, `json.at(index)`, `json.path(steps)` | Mo | `lib/json.mo` | a path's steps are `steps.split(".")`, each a key in an object and an index in an array; the empty path is the value itself |
| `text_at`, `int_at`, `bool_at` and `list_at` on a `Json` | Mo | `lib/json.mo` | `path`, then the one kind of value each gives |
| `Json.int(n)`, `Json.decimal(d)`, `Json.float(f)` | Mo | `lib/json.mo` | |
| `to_int`, `to_decimal`, `to_float` and `to_text` on a `JsonNumber` | Mo | `lib/json.mo` | the parser has already checked JSON's own number syntax; `to_float` is `Text.to_float` on the number's text, and `to_int` and `to_decimal` first write it without its exponent, so `1.5e1` is the `Int` 15 |
| `value.to_json`, `T.to_json(value)` | lowering | `crates/mo-lower/src/abilities.rs` | derived over records, choice cases (`snake_case` tags), tuples and collections, or calls the declaring module's `to_json` |
| `Json.encode(value)`, `Json.encode_pretty(value)` | Mo | `lib/json.mo` | `value.to_json` followed by `to_text` or `pretty` |
| `Json.decode[T](input)`, `Json.decode_strict[T](input)` | lowering | `crates/mo-lower/src/abilities.rs` | `Json.parse` (after `Bytes.decode_utf8` for `Bytes`), then derived or custom `from_json` with dotted error paths |
| `Json.from_json[T](json)`, `Json.from_json_strict[T](json)` | lowering | `crates/mo-lower/src/abilities.rs` | derived field and case decoding, or the declaring module's `from_json` |
| `Json.schema[T]()` | lowering | `crates/mo-lower/src/abilities.rs` | structural JSON Schema object for `T`, with `$ref` on recursive nominal types |

## BTreeMap

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `BTreeMap` | Mo | `lib/b-tree-map.mo` | AA tree with ordered traversal and logarithmic updates |


## PriorityQueue

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `PriorityQueue` | Mo | `lib/priority-queue.mo` | binary min-heap using indexed list updates |

## Url

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `Url` | Mo | `lib/url.mo` | URI parsing, reference resolution, and percent encoding |

## Path

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `Path` | Mo | `lib/path.mo` | lexical POSIX path processing |

## Cli

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `Cli` | Mo | `lib/cli.mo` | declarative command specs, argument parsing, and deterministic help |

## Base64

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `Base64` | Mo | `lib/base64.mo` | standard and URL-safe alphabets on the native base64url codec |

## Csv

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `Csv` | Mo | `lib/csv.mo` | quoted field state machine and CRLF writer |

## Ndjson

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `Ndjson` | Mo | `lib/ndjson.mo` | line-oriented JSON with typed decode and line errors |

## Toml

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `Toml` | Mo | `lib/toml.mo` | recursive parser, TOML value representation, and typed decode via Json |

## Uuid

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `Uuid` | Mo | `lib/uuid.mo` | UUIDv4, UUIDv7, and ULIDs with explicit clock and randomness |

## Regex

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `validate_raw` | primitive | `REGEX_VALIDATE_RAW` | |
| `captures_raw` | primitive | `REGEX_CAPTURES_RAW` | |
| `replace_raw` | primitive | `REGEX_REPLACE_RAW` | |
| `split_raw` | primitive | `REGEX_SPLIT_RAW` | |

## Compress

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `gzip_raw` | primitive | `COMPRESS_GZIP_RAW` | |
| `gunzip_raw` | primitive | `COMPRESS_GUNZIP_RAW` | |
| `deflate_raw` | primitive | `COMPRESS_DEFLATE_RAW` | |
| `inflate_raw` | primitive | `COMPRESS_INFLATE_RAW` | |
| `zstd_compress_raw` | primitive | `COMPRESS_ZSTD_COMPRESS_RAW` | |
| `zstd_decompress_raw` | primitive | `COMPRESS_ZSTD_DECOMPRESS_RAW` | |

## Tz

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `offset_raw` | primitive | `TZ_OFFSET_RAW` | |
| `resolve_local_raw` | primitive | `TZ_RESOLVE_LOCAL_RAW` | |

## Http

`Http` is written in Mo on `Url`, `Bytes`, `Compress`, and the `Network` capability.
It reads headers and frames response bodies in bounded chunks. Reuse is
opt-in and happens after parsing a complete response.

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `Http.get(url)`, `Http.post(url)`, `Http.put(url)`, `Http.patch(url)`, `Http.delete(url)`, `Http.request(method, url)` | Mo | `lib/http.mo` | |
| `header`, `with_header`, `add_header`, `bearer`, `query`, `form`, `json`, `text`, `bytes`, `within`, and `max_body` on a `Request` | Mo | `lib/http.mo` | each gives a changed copy and checks nothing; `send` reports a bad URL, method or header |
| `request.send(network)` | Mo | `lib/http.mo` | reads a full response and decodes gzip or deflate within the body budget |
| `follow_redirects`, `keep_alive`, `idle_timeout`, `total_timeout`, and `multipart` on a `Request` | Mo | `lib/http.mo` | opt into bounded redirects, reuse and deterministic multipart framing |
| `Http.open_stream(request, network)`, `status`, `headers`, `header`, `stream_status`, `stream_headers`, `stream_header`, `next_chunk`, `next_sse_event`, `collect` | Mo | `lib/http.mo` | streaming response handle (`Stream`) yielding decoded HTTP chunks and parsed WHATWG `SseEvent` frames incrementally without buffering the whole body first |
| `ok?`, `header(name)`, `headers_named(name)`, `text`, `json`, and `decode_json[T]` on a `Response` | Mo | `lib/http.mo` | `json` is `Json.parse` on the body |
| `Http.reply(status, body)`, `Http.replies(exchanges)` | Mo | `lib/http.mo` | for tests: `replies` writes each request with the writer `send` uses, under its host and port |

## Process

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `default_options`, `spawn`, `spawn_linked` | Mo | `lib/process.mo` | Supply the default mailbox and heap limits |
| `with_mailbox`, `ask` | Mo | `lib/process.mo` | Scope a mailbox and monitor a request |
| `monitor`, `link`, `unlink`, `stop_process` | Mo | `lib/process.mo` | Accept a typed Pid and use its owner identifier |

## Processes

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `spawn` | host | `PROCESSES_SPAWN` | Start an isolated child |
| `spawn_linked` | host | `PROCESSES_SPAWN_LINKED` | Start and link atomically |
| `open_mailbox` | host | `PROCESSES_OPEN_MAILBOX` | Allocate a caller-owned mailbox |
| `max_children` | host | `PROCESSES_MAX_CHILDREN` | Restrict child creation |
| `monitor` | host | `PROCESSES_MONITOR` | Deliver Down to an owned mailbox |
| `demonitor` | host | `PROCESSES_DEMONITOR` | Remove a monitor |
| `link` | host | `PROCESSES_LINK` | Link process lifetimes |
| `unlink` | host | `PROCESSES_UNLINK` | Remove a link |
| `stop` | host | `PROCESSES_STOP` | Called as `stop_process(id, timeout)` in Mo because `stop` is a keyword |
| `self_id` | host | `PROCESSES_SELF_ID` | Identify the caller |
| `alive?` | host | `PROCESSES_ALIVE` | Check process liveness |
| `simulated` | host | `PROCESSES_SIMULATED` | Select seeded scheduling in specs |

## Pid(T)

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `send` | host | `PID_SEND` | Try bounded delivery |
| `send_wait` | host | `PID_SEND_WAIT` | Wait for mailbox space until the deadline |
| `alive?` | host | `PID_ALIVE` | Check mailbox liveness |
| `id` | host | `PID_ID` | Identify the owner |

## Mailbox(T)

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `receive` | host | `MAILBOX_RECEIVE` | Receive data with a deadline |
| `receive_signal` | host | `MAILBOX_RECEIVE_SIGNAL` | Receive data or control signals |
| `trap_exits` | host | `MAILBOX_TRAP_EXITS` | Route link exits to the mailbox |
| `len` | host | `MAILBOX_LEN` | Count queued items |
| `close` | host | `MAILBOX_CLOSE` | Release the mailbox and wake senders |

## Supervisor

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `child`, `spec`, `start` | Mo | `lib/supervisor.mo` | Pure-Mo OTP supervision trees (`OneForOne`, `OneForAll`, `RestForOne`) with restart intensity and bounded reverse-order shutdown |

## Task

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `all`, `both`, `race`, and `map_bounded` | Mo | `lib/task.mo` | Pure-Mo structured concurrency built on `Processes`, `open_mailbox`, `monitor`, and `stop_process` |

## HttpServer

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `allow_bind` | host | `HTTP_SERVER_ALLOW_BIND` | Monotonically restrict bind `(host, port)` rules |
| `bind` | host | `HTTP_SERVER_LISTEN` | Bind TCP/TLS or fake HTTP/1.1 listener with body and idle limits |
| `fake` | host | `HTTP_SERVER_FAKE` | Spec-only deterministic in-memory HTTP server capability |
| `open_fake` | host | `HTTP_SERVER_FAKE_OPEN` | Spec-only in-memory HTTP/streaming/SSE client request |
| `open_fake_ws` | host | `HTTP_SERVER_FAKE_WS` | Spec-only in-memory WebSocket client peer |
| `config`, `with_tls`, `with_max_body`, `with_idle_timeout`, `listen`, `request`, `respond`, `send`, `serve`, `start`, `shutdown`, `read_all_chunks`, `response`, `text`, `bytes`, `html`, `json_status`, `redirect`, `no_content`, `with_header`, `header`, `headers_named`, `query_param`, `body_text` | Mo | `lib/http-server.mo` | Pure-Mo request/response/SSE types, builders, accept loops, and graceful shutdown |

## HttpServer.Listener

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `port` | host | `HTTP_LISTENER_PORT` | Query bound TCP or fake port |
| `accept_spawn` | host | `HTTP_LISTENER_ACCEPT_SPAWN` | Accept one connection and spawn an isolated handler process |
| `close` | host | `HTTP_LISTENER_CLOSE` | Stop accepting new connections and release the listener |

## HttpServer.Exchange

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `read_request` | host | `HTTP_EXCHANGE_REQUEST` | Read next HTTP/1.1 request head and bounded body |
| `body_reader` | host | `HTTP_EXCHANGE_BODY_READER` | Stream incoming request body chunks |
| `write_response` | host | `HTTP_EXCHANGE_RESPOND` | Write a complete HTTP/1.1 response with keep-alive support |
| `start_stream` | host | `HTTP_EXCHANGE_START_STREAM` | Begin a chunked streaming HTTP/1.1 response |
| `start_sse` | host | `HTTP_EXCHANGE_START_SSE` | Begin a Server-Sent Events stream |
| `upgrade_ws` | host | `HTTP_EXCHANGE_UPGRADE_WS` | Perform RFC 6455 WebSocket upgrade handshake |

## HttpServer.BodyReader

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `next_chunk` | host | `HTTP_BODY_READER_NEXT` | Read the next bounded chunk with a deadline |

## HttpServer.BodyWriter

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `write_chunk` | host | `HTTP_BODY_WRITER_WRITE` | Write one chunked-encoding body frame |
| `finish` | host | `HTTP_BODY_WRITER_FINISH` | Terminate a chunked streaming response |

## HttpServer.SseStream

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `write_event` | host | `HTTP_SSE_SEND` | Format and flush one CR/LF-sanitized SSE event |
| `ping` | host | `HTTP_SSE_PING` | Write an SSE keep-alive comment frame |
| `close` | host | `HTTP_SSE_CLOSE` | Close the SSE stream |

## HttpServer.WebSocket

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `receive` | host | `HTTP_WS_RECEIVE` | Receive the next RFC 6455 message or close frame |
| `send_text` | host | `HTTP_WS_SEND_TEXT` | Send an RFC 6455 UTF-8 text frame |
| `send_bytes` | host | `HTTP_WS_SEND_BYTES` | Send an RFC 6455 binary frame |
| `ping` | host | `HTTP_WS_PING` | Send an RFC 6455 ping control frame |
| `close` | host | `HTTP_WS_CLOSE` | Send an RFC 6455 close frame and close the socket |

## Websocket

The WebSocket client uses the framing code shared with the server in
`crates/mo-host/src/websocket.rs`.

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `connect`, `with_headers` | Mo | `lib/websocket.mo` | opens the connection and checks the upgrade handshake |
| `send_text`, `send_bytes`, `ping`, `next`, `close` | Mo | `lib/websocket.mo` | manages masked client messages, ping replies, and closes |

## Api

`Api` is a module of the library, written in Mo (`lib/api.mo`), supplying the
`Request` and `Response` types and routing, query, path, CORS, SSE and OpenAPI
helpers that lowered `api` servers (`crates/mo-lower/src/apis.rs`) and handlers call.

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `Api.request(method, target)`, `Api.get(target)`, `Api.post(target)`, `Api.put(target)`, `Api.patch(target)`, `Api.delete(target)` | Mo | `lib/api.mo` | splits `target` at `?` into normalized path and percent-decoded query list |
| `with_header`, `add_header`, `with_bearer`, `with_query`, `with_json`, `with_text` and `with_bytes` on an `Api.Request` | Mo | `lib/api.mo` | immutable request builders for `ApiTest.send` and middleware helpers |
| `header`, `headers_named`, `bearer_token`, `query_param` and `text` on an `Api.Request` | Mo | `lib/api.mo` | case-insensitive single and multi-header lookup and Bearer extraction |
| `Api.response(status, headers, body)`, `Api.json_response(status, value)`, `Api.text_response(status, body)`, `Api.html_response(status, html)`, `Api.no_content()`, `Api.redirect(location)`, `Api.redirect_see_other(location)`, `Api.redirect_with(status, location)`, `Api.sse_response(events)`, `Api.sse_stream(topics, initial)`, `Api.sse_stream_with(topics, last_id, retry_ms, initial)`, `Api.sse_relay_stream(net, initial, relay)`, `Api.websocket(topics, to)`, `Api.websocket_with(topics, to, on_connect, on_close)`, `Api.serve_static_fake(req, prefix, dir, files)` | Mo | `lib/api.mo` | response constructors, 3xx redirects, one-shot/streaming SSE, capability-gated outbound HTTP-to-SSE relay, WebSocket accept (with optional lifecycle hooks) and `ApiTest.send` static asset serving |
| `ok?`, `with_header`, `add_header`, `with_sse_subscribe`, `with_sse_relay`, `with_sse_publish`, `with_sse_publish_json`, `with_ws_connect`, `with_ws_close`, `with_job`, `with_job_json`, `header`, `headers_named`, `sse_subscribe_topics`, `sse_relay_spec`, `sse_published_events`, `spawned_jobs`, `text` and `json` on an `Api.Response` | Mo | `lib/api.mo` | response header appending, typed `Response.effects: List(Effect)` directives (`SseSubscribe`, `SsePublishEffect`, `SseRelayEffect`, `WebSocketUpgrade`, `SpawnJob`), and `ApiTest.send` inspection |
| `Api.encode_job_payload(payload)`, `Api.parse_job_payload(raw)`, `Api.unknown_job_error(name)`, `Api.sqlite_job_error(err)`, `Api.mcp_parse_request(request, tools)`, `Api.mcp_tool_ok(id, text, structured)`, `Api.mcp_tool_err(id, msg)` | Mo | `lib/api.mo` | JSON payload encoding/decoding for lowered `%api.job`/`ApiTest.run_job` and MCP `"2025-06-18"` JSON-RPC request/response helpers |
| `ApiTest.send(module, request, ...)`, `ApiTest.run_job(module, name, payload, ...)`, `ApiTest.mcp_call(app, path, tool, args, ...)` | lowering | `crates/mo-lower/src/apis.rs` | spec-only direct calls to `Module.%api.dispatch` and `Module.%api.job`, plus `tools/call` dispatch over `app.send` with real or synthesized fake capabilities and actors |

## Actor

`actor Name ... end` declares a typed in-process BEAM actor capability, and
`durable actor Name ... end` adds deterministic durable storage and schema
migration (reference 11.7). Ephemeral actors compile calls over `MO_SIM_SEND`
against deterministic tests or `SharedActorRuntime`; durable actors are backed
by `ServiceStore` and `ServiceLoop` across both tests and `mo serve`.

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `Actor.start(Type)` | instruction | `SIM_START` | spec-only deterministic actor handle backed by `ServiceStore` |
| `Actor.start_at(Type, time)` | lowering | `crates/mo-lower/src/applications.rs` | spec-only deterministic actor handle with explicit initial fake time on `MO_SIM_START` |
| `Actor.send(handle, Type.call, ...)` | instruction | `SIM_SEND` | explicit tool dispatch returning `Result(Reply, SimulationError)` with state projected out |
| `Actor.state(handle)` | lowering | `crates/mo-lower/src/applications.rs` | spec-only read of current actor state returning `Result(State, SimulationError)` via synthetic read-only `%actor.state` on `MO_SIM_SEND` |
| `Actor.advance(handle, duration)` | instruction | `SIM_ADVANCE` | every due deadline on the fake timeline |
| `Actor.crash(handle)` | instruction | `SIM_CRASH` | discard loop, retain open store and clock |
| `Actor.restart(handle)` | instruction | `SIM_RESTART` | real recovery and fresh supervisor |

## Clock

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `now` | host | `CLOCK_NOW` | |
| `sleep(duration)` | host | `CLOCK_SLEEP` | `nanosleep` on a real clock, instant advance on `Clock.fixed` |
| `Clock.fixed(time)` | host | `CLOCK_FIXED` | a fake, for spec code only (reference 12.4) |
| `Clock.with_jitter(clock, seed, max_skew)` | host | `CLOCK_WITH_JITTER` | spec-only deterministic clock jitter over a fake clock |
| `monotonic` | host | `CLOCK_MONOTONIC` | |

## Random

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `int(low, high)` | host | `RANDOM_INT` | |
| `Random.seeded(seed)` | host | `RANDOM_SEEDED` | a fake, for spec code only (reference 12.4) |

## SecureRandom

Real cryptographic randomness draws OS entropy via `getrandom` in `crates/mo-host/`
(failing closed on OS entropy errors). `SecureRandom.seeded` produces a deterministic
SHA-256 counter stream for tests, examples, and promises.

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `bytes(count)` | host | `SECURERANDOM_BYTES` | CSPRNG byte stream (`0..65536` bytes per call; real uses OS `getrandom`) |
| `SecureRandom.seeded(seed)` | host | `SECURERANDOM_SEEDED` | deterministic fake CSPRNG, for spec code only (reference 12.4) |

## Crypto

`Crypto` (`use Crypto`) runs pure-Rust cryptographic primitives (`sha2`, `hmac`, `subtle`,
`aes-gcm`, `scrypt`, `ring`, `zeroize`) in `crates/mo-prim/src/crypto.rs` and exposes typed
`CryptoError` and `SignatureAlg` wrappers in `lib/crypto.mo`.

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `Crypto.sha256(data)` | primitive | `CRYPTO_SHA256` | pure-Rust `sha2::Sha256` |
| `Crypto.hmac_sha256(key, data)` | primitive | `CRYPTO_HMAC_SHA256` | pure-Rust `hmac` + `sha2::Sha256` |
| `Crypto.hmac_sha1(key, data)` | primitive | `CRYPTO_HMAC_SHA1` | pure-Rust `ring::hmac` HMAC-SHA1 (for RFC 6238 TOTP) |
| `Crypto.constant_time_eq?(a, b)` | primitive | `CRYPTO_CONSTANT_TIME_EQ` | `subtle::ConstantTimeEq` without early exit on equal-length inputs |
| `Crypto.seal_raw(key, nonce, plaintext, aad)` | primitive | `CRYPTO_SEAL_RAW` | `aes_gcm::Aes256Gcm` returning ciphertext plus 16-byte tag or error tag |
| `Crypto.open_raw(key, nonce, ciphertext, aad)` | primitive | `CRYPTO_OPEN_RAW` | `aes_gcm::Aes256Gcm` verifying the 16-byte tag before releasing plaintext |
| `Crypto.hash_password_raw(password, salt)` | primitive | `CRYPTO_HASH_PASSWORD_RAW` | pure-Rust `scrypt` (`ln=15,r=8,p=1`) producing a PHC string |
| `Crypto.verify_password(password, encoded)` | primitive | `CRYPTO_VERIFY_PASSWORD` | strict PHC scrypt parser with DoS bounds + `scrypt` + `subtle::ConstantTimeEq` |
| `Crypto.verify_signature_raw(alg, public_key, message, signature)` | primitive | `CRYPTO_VERIFY_SIGNATURE_RAW` | pure-Rust `ring::signature` detached verification (Ed25519, ES256, RS256) |
| `Crypto.seal(key, nonce, plaintext, aad)` | Mo | `lib/crypto.mo` | wraps `seal_raw` into `Result(Bytes, CryptoError)` |
| `Crypto.open(key, nonce, ciphertext, aad)` | Mo | `lib/crypto.mo` | wraps `open_raw` into `Result(Bytes, CryptoError)` |
| `Crypto.hash_password(password, salt)` | Mo | `lib/crypto.mo` | wraps `hash_password_raw` into `Result(Text, CryptoError)` |
| `Crypto.verify_signature(alg, public_key, message, signature)` | Mo | `lib/crypto.mo` | typed `SignatureAlg` wrapper over `verify_signature_raw` |
| `sha512` | primitive | `CRYPTO_SHA512` | |
| `hmac_sha512` | primitive | `CRYPTO_HMAC_SHA512` | |
| `blake3` | primitive | `CRYPTO_BLAKE3` | |
| `ed25519_public_key_raw` | primitive | `CRYPTO_ED25519_PUBLIC_KEY_RAW` | |
| `ed25519_sign_raw` | primitive | `CRYPTO_ED25519_SIGN_RAW` | |
| `p256_public_key_raw` | primitive | `CRYPTO_P256_PUBLIC_KEY_RAW` | |
| `p256_sign_raw` | primitive | `CRYPTO_P256_SIGN_RAW` | |

## Date

`Date` (`use Date`) is a pure-Mo calendar date module in `lib/date.mo` providing an opaque
validated Gregorian `Date` (years 1..9999) with custom `Text` and `Json` (`"YYYY-MM-DD"`).

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `Date.from_ymd(year, month, day)` | Mo | `lib/date.mo` | validates Gregorian year, month, and leap-year day bounds |
| `Date.parse_iso(text)` | Mo | `lib/date.mo` | strict `"YYYY-MM-DD"` ASCII parser |
| `Date.from_time_utc(time)` | Mo | `lib/date.mo` | extracts UTC Gregorian calendar date from `Time` |
| `to_iso`, `to_text`, `to_json`, `from_json` | Mo | `lib/date.mo` | `"YYYY-MM-DD"` formatting and custom `Text` / `Json` abilities |
| `year`, `month`, `day`, `year_month`, `weekday`, `days_in_month` | Mo | `lib/date.mo` | component accessors and exact Gregorian weekday / month-length helpers |
| `add_days`, `add_months`, `days_between`, `first_of_month`, `end_of_month`, `short_label` | Mo | `lib/date.mo` | exact integer calendar arithmetic with safe month-end clamping and formatting |

## Unicode16

`lib/unicode16.mo` supplies the module and tests its primitive operations against
the reference's section 14 and the Unicode policy below.

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `Unicode16.graphemes(text)` | primitive | `UNICODE16_GRAPHEMES` | |
| `Unicode16.display_width(text)` | primitive | `UNICODE16_DISPLAY_WIDTH` | |
| `Unicode16.normalize_nfc(text)` | primitive | `UNICODE16_NORMALIZE_NFC` | |
| `Unicode16.lowercase(text)` | primitive | `UNICODE16_LOWERCASE` | |
| `Unicode16.uppercase(text)` | primitive | `UNICODE16_UPPERCASE` | |
| `Unicode16.letter?(c)` | primitive | `UNICODE16_LETTER` | Char → Bool; General_Category L (`Lu`, `Ll`, `Lt`, `Lm`, `Lo`) |
| `Unicode16.digit?(c)` | primitive | `UNICODE16_DIGIT` | Char → Bool; General_Category `Nd` |

These trusted primitives use Unicode **16.0.0**, independent of the host's
locale or Unicode library. `letter?` and `digit?` classify one code point,
without normalization. Neither includes `Nl`, `No` or marks; `letter?` is not
the derived Alphabetic property. Their flags in `crates/mo-prim/src/unicode16_data.rs`
come from the pinned `UnicodeData.txt`, including its First/Last ranges.
`graphemes` returns the default extended grapheme
clusters of UAX #29 revision 45, without tailoring or changing their bytes.
`normalize_nfc` implements canonical decomposition, ordering and composition,
not compatibility normalization. Case conversion uses full mappings from
`UnicodeData` and `SpecialCasing`, including language-insensitive final sigma
on the original text; Turkish, Azeri and Lithuanian rules are excluded. It
does not normalize its result.

Final sigma skips `Case_Ignorable` scalars before testing `Cased`, following
ICU, CPython and Rust. This also skips the 267 Unicode 16.0 scalars with both
properties; they do not establish or terminate the cased context. In
particular, `lowercase("ʰΣ")` is `"ʰσ"`, not `"ʰς"`. This resolves the
overlap in the literal wording of Unicode Table 3-17.

`display_width` is a deterministic column estimate, **not a terminal or font
measurement**. Split the original text into the same extended graphemes and
sum their widths. A grapheme's width is the maximum of its scalar widths:

- General categories `Mn`, `Mc`, `Me` and `Default_Ignorable_Code_Point` have
  width 0; this takes precedence over East Asian Width.
- C0 and C1 controls and DEL have width 0, including tabs and line endings.
  CRLF is one grapheme of width 0. There are no tab stops, cursor movements
  or line resets in this calculation (D238).
- East Asian Width `W` and `F` have width 2; all other scalars have width 1.
  Ambiguous width stays 1.
- An unpaired regional indicator has width 1, despite its
  `Emoji_Presentation` property. A regional-indicator pair gives the
  grapheme width 2 (D238).
- Emoji presentation gives width 2 to the whole grapheme: a scalar with
  `Emoji_Presentation` other than a regional indicator, a registered base
  plus emoji selector U+FE0F, or a keycap `#`, `*`, `0`–`9` plus optional
  U+FE0F and U+20E3. Regional-indicator pairs,
  modifier, tag and ZWJ sequences with emoji-presenting components therefore
  have width 2, not the sum of their components. A text selector does not
  override a scalar's `W`/`F` width.

An empty text or a grapheme consisting only of zero-width scalars has width
0. This policy deliberately gives width 1 to multi-letter Indic conjuncts
and width 2 to conjoining wide Hangul. Unlike Rust's `unicode-width` 0.2,
Mo takes a maximum per grapheme instead of summing scalar widths with
ligature rules, and treats spacing combining marks (`Mc`) as zero. For
example, `का` has width 1 in Mo and 2 there. Single scalars and complex
clusters can therefore differ; neither policy specifies a font's rendering.
Mo's policy is versioned with `Unicode16`, not the environment.

## Functions

Functions have no abilities (reference 9.2).

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `f(a, b)`, calling a function value | instruction | `call_closure`, or `tail_call_closure` in tail position | |

## Inspect

`Inspect` (`use Inspect`) defines Moldable `InspectView` projections (`Summary`, `Table`, `Tree`, `KeyValues`, `Diff`) rendered by `--admin-socket`, `/__mo`, and `mo rewind`.

| Function | Where | Implemented by | Why |
| --- | --- | --- | --- |
| `summary(text)`, `table(title, columns, rows)`, `tree(label, children)`, `key_values(title, entries)`, `diff(before, after)` | Mo | `lib/inspect.mo` | constructors for structured Moldable inspector views |
| `to_json(view)`, `render_json(view)` | Mo | `lib/inspect.mo` | `Json` ability implementation and canonical JSON text renderer |
