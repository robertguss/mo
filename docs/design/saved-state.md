# Saved service state, version 1

This internal disk format binds records to a compiled program. Whole-program
upgrades explicitly adopt or migrate the saved state, as described below.

## Ownership and transactions

`crates/mo-heap/src/saved.rs` owns bounded encoding, decoding and validation against
trusted runtime type descriptors. `crates/mo-service/src/store/mod.rs` owns SQLite
connections, transactions and record envelopes. `crates/mo-service/src/binary/log_record.rs`
defines the log payload, and `crates/mo-service/src/service_loop/mod.rs` owns disk-backed
replay and handler selection. `crates/mo-vm/src/simulation.rs` runs the in-process simulation.

The embedding owns one store per service and keeps it alive across service
restarts. The runtime alone receives the store capability. Its `LOAD`, `APPEND`
and `SNAPSHOT` operations are declared as `STOREOP` entries in `hostops.def`.
They have no Mo signature or bytecode opcode. Ordinary `HOSTOP` readers ignore
them. `ServiceStore::open(None)` selects an in-memory SQLite database using the
same transactions and record format. A supplied path must name a disk file.
Empty paths return `StoreStatus::EmptyPath`, the literal `:memory:` returns
`StoreStatus::MemoryPath`, and existing zero-byte files return `StoreStatus::Corrupt`.
`StoreStatus::text()` supplies fixed, path-free error text and returns `None` for `Ok`.

SQLite is bundled statically via `rusqlite` (zero system `libsqlite3` dynamic linkage),
with per-connection page-cache bounds (`MO_LIMIT_STORE_CACHE_KIB`, 256 KiB), row-size
ceilings (`MO_LIMIT_STORE_ROW`), and at most `MO_LIMIT_STORES` (8) stores open at once.
The service store budget is separate from the VM process heap. The simulation's
in-memory store uses the same saved-value and log formats.

Disk stores use rollback journals (`journal_mode=DELETE`) and
`synchronous=EXTRA`, including SQLite's directory synchronization after journal
deletion. The parent directory must already exist. Durability depends on the
filesystem and device honoring synchronization. No power-loss test or remote
backup guarantee is implied by the process-crash tests.

The recovery database contains three strict tables:

```sql
CREATE TABLE head(id INTEGER PRIMARY KEY CHECK(id=1), seq INTEGER NOT NULL) STRICT;
CREATE TABLE snapshot(id INTEGER PRIMARY KEY CHECK(id=1), record BLOB NOT NULL) STRICT;
CREATE TABLE log(seq INTEGER PRIMARY KEY, record BLOB NOT NULL) STRICT;
```

The head sequence has its own row so that an append rewrites a few bytes, not
the snapshot. `head` lets recovery detect lost log records at the end, which
consecutive sequence numbers alone cannot.

Host verifies the table definitions, disables triggers and views, disables
trusted schema features, and enables SQLite defensive mode. There is no SQL
interface for handlers. SQLite SQL is bounded by `MO_LIMIT_STORE_SQL` (4096
bytes). Every record payload, whether a snapshot's encoded state or a log
message, is at most `MO_LIMIT_SAVED_BYTES` (16 MiB). Its frame adds 34 bytes,
and SQLite's row limit (`MO_LIMIT_STORE_ROW`) leaves room for that frame and
SQLite's own record header, so the store accepts every payload the runtime can
produce. A state-changing message whose log payload would exceed the limit
receives a memory refusal.

The initial snapshot is sequence zero. Its transaction sets `user_version=1`.
An initialized store missing its head or snapshot row is corrupt, not empty.
`APPEND` inserts exactly the next sequence and advances `head` in one
transaction.
`SNAPSHOT` replaces the snapshot at the current head and deletes the covered
log in one transaction. `MO_LIMIT_SERVICE_SNAPSHOT_MESSAGES` is 100. Recovery
allows a 100-message tail because a crash or write failure can occur between
that append and the corresponding snapshot commit. An open that recovers to a
due sequence whose snapshot is missing takes it then; an open whose snapshot
already covers the head writes nothing.

For each successful state-changing handler, the runtime encodes and commits the
message and takes any due snapshot before replying. Read-only successful replies
and application `Error` replies write nothing. Failed handlers can write a diagnostic
pair independently of the recovery head and log. A store marked unsafe after a write
failure stops the server. Reopening recovers any committed message, so retrying a
request after an uncertain commit can apply it twice.

`LOAD` reads a consistent snapshot and consecutive log records. Recovery stages
state privately and publishes nothing until the entire transaction succeeds.
It validates each message's handler, update classification, arrival time,
arity and typed arguments before calling the handler. Replay has the same
work and heap limits as live calls, checks the resulting-state checksum and
emits no replies. Timers restart with one fresh tick each; elapsed downtime
does not generate historical ticks. Committed ticks in the tail are replayed
with their original arrival times. Disk-backed recovery refuses a record when its
handler fails or the value decoder cannot reconstruct its state. The in-process
simulation can report a handler budget refusal as `Memory` or `Work`.

SQLite creates the database file empty and fills it in the first commit. A
crash during the very first open therefore leaves a zero-byte file, which a
later open refuses like any other truncated store. No message was acknowledged
from such a file, so deleting it, and any `-journal` file beside it, is safe
while no process has it open; the runtime does not do so itself.

## Record envelope

All integers are little-endian, without padding. Signed values use two's
complement. No address, native struct layout or runtime type index is stored.
Every read checks the remaining span before advancing. Trailing bytes are
invalid. FNV-1a-64 checksums use offset 14695981039346656037 and multiplier
1099511628211, with arithmetic modulo 2^64. They detect accidental corruption,
not deliberate modification or rollback of an entire valid database.

| Field | Bytes | Meaning |
| --- | ---: | --- |
| Magic and version | 5 | `4d 4f 53 54 01` (`MOST`, version 1) |
| Kind | 1 | 1 for a log message, 2 for a snapshot |
| Sequence | 8 | Unsigned, at most INT64_MAX |
| Image key | 8 | Program checksum XOR (service descriptor index shifted left 32) |
| Payload length | 4 | Exact number of payload bytes |
| Payload | variable | As specified below |
| Checksum | 8 | FNV-1a-64 of every preceding byte |

The program checksum is FNV-1a-64 of the bytes the bytecode checksum covers,
without the `files` section (`bytecode.md` section 3). The data folder names the
store, and the image key only guards that the same compiled program wrote it.
So the spelling of `FILE`, the folder a program lives in and the folder holding
`lib/` do not reach it, and everything else after the file's header does,
including debug spans.

A snapshot payload is one encoded value of the service's state type.
A message payload has these fields, in order:

1. Timer flag, one byte, exactly 0 or 1.
2. Handler table index, four bytes, in the tool or timer table respectively.
3. Arrival time, eight signed bytes of UTC microseconds, within years 1 to 9999.
4. Argument count, four bytes. A timer has zero arguments.
5. FNV-1a-64 of the encoded resulting state, eight bytes.
6. Each argument in declaration order, with a four-byte byte length followed
   by its complete encoded value. State and arrival time are not arguments here.

## Encoded values

An encoded value begins with `4d 4f 53 56 01` (`MOSV`, version 1), a four-byte
schema length, the schema bytes, and the value payload. The decoder generates
the expected schema from the trusted runtime descriptor and compares it byte
for byte. It never builds runtime types from untrusted schema bytes.

Schema traversal assigns IDs from zero on first visit, before visiting children.
A repeated type is byte 255 followed by its four-byte traversal ID. A first
visit starts with one fixed type tag:

| Tags | Types in tag order |
| --- | --- |
| 0 to 6 | Unit, Bool, Byte, Int, Float, Char, Time |
| 7 to 12 | Duration, Decimal, Range, Text, Bytes, BigInt |
| 13 to 18 | Tuple, List, Set, Map, Record, Choice |

Record and Choice then carry their nominal name. A name is its four-byte UTF-8
byte length followed by its bytes; absent names have length zero. Every first
visit then carries a four-byte type-parameter count and those parameter
schemas in order. Next comes a four-byte group count: the case count for
Choice, one otherwise. Each Choice group starts with its case name and a
one-byte unnamed-fields flag. Every group has a four-byte field count and,
for each field, its name and type schema in declaration order. There are no
schema entries for functions, environments or capabilities, even in empty
collections. Names and ordering are retained exactly, with no normalization.

Value payloads have these layouts:

| Type | Payload |
| --- | --- |
| Unit | No bytes |
| Bool, Byte | One byte; Bool is exactly 0 or 1 |
| Char | Four-byte Unicode scalar, excluding surrogates |
| Int, Duration | Eight signed bytes |
| Float | Eight bytes of IEEE 754 binary64 bits |
| Time | Eight signed microsecond bytes, validated against the runtime time limits |
| Decimal | Sixteen signed bytes; the reserved minimum 128-bit value is invalid |
| Range | Start and end, eight signed bytes each |
| Text, Bytes | Four-byte byte length, then bytes; Text must be valid UTF-8 |
| BigInt | One-byte sign (0 zero, 1 positive, 2 negative), then length and little-endian magnitude bytes; zero has empty magnitude, nonzero magnitude has a nonzero last byte |
| List | Four-byte element count, then typed element payloads |
| Set | Four-byte element count, then distinct elements in insertion order |
| Map | Four-byte entry count, then distinct key/value pairs in insertion order |
| Tuple, Record | Four-byte field count, then fields in descriptor order |
| Choice | Four-byte case index, four-byte field count, then that case's fields |

Nested values omit schema and magic. Sharing is expanded, not serialized as
native links. Recursive schemas use backreferences; value trees do not.
Decoding rejects duplicate map keys and set elements rather than silently
discarding them. The selected layout comes from the trusted image, not disk.

Both schema and value traversal stop at 128 levels (`MO_LIMIT_SAVED_DEPTH`).
Values are bounded by 1,048,576 visited nodes (`MO_LIMIT_SAVED_NODES`), the
existing collection and byte limits, the 16 MiB payload limit and the remaining
heap budget. Failure leaves the output unchanged and releases partial values.

Because sharing is expanded, a decoded value can need more heap than the live
value it came from. A store-backed service therefore passes the initial state,
each state-changing tool's arguments and each new state through encode and
decode in its own heap before accepting them. The live service then holds the
same unshared values that recovery will build. A value that cannot be copied
this way receives a memory refusal, so an acknowledged update cannot be too large
to recover. A supervisor restart keeps the in-memory state without rereading the store.

## Refusal and verification

Disk-backed recovery reports `ServiceStatus::Corrupt` for damaged or incompatible
saved data, `ServiceStatus::Memory` for a store memory refusal, and
`ServiceStatus::StoreIo` for store I/O, lock, or handle failures. The simulation
reports malformed or incompatible saved values as `SavedInvalid`.

`crates/mo-heap/src/saved.rs` tests scalar and compound encodings and rejects malformed
values. `crates/mo-service/tests/service_unit.rs` checks on-disk framing, snapshot and log
persistence, and offline history. `ci/check_offline.py` checks recovery and replay against
live and stopped service data, and `ci/check_kill_loop.py` checks recovery after process kills.

## Retained diagnostics

The `failure` and `failure_state` strict tables (`crates/mo-service/`, `crates/mo-upgrade/`) are created in the same open
transaction as the recovery tables. Recovery schemas and `user_version` are unchanged.
Kinds 3 and 4 use the existing MOST envelope and bind pre-state and message bytes
atomically to a retained id. The message has its own versioned, bounded payload reader.
A clean resource refusal rolls back and verifies the connection can read `head`.
Damaged diagnostic rows also produce a clean refusal. They never stop the service,
and reading them reports `StoreStatus::Corrupt`. A failed rollback or commit error poisons
the handle and requires close/recovery.
Record ids are published only after successful commit. Snapshots never prune diagnostics.

## Whole-program upgrades and local administration

Whole-program upgrades are implemented in `crates/mo-upgrade/` and `crates/mo-service/`. Activation atomically records the source bundle, migrated snapshot, and
program identities in a version-2 data folder that older readers refuse. Live
upgrades and operator views run over an opt-in mode-`0600` local Unix domain socket
(`--admin-socket PATH`), with candidate compilation in a confined child process.
Write access to the data folder confers the authority to replace the running program.
An earlier external approval door (`mo intent`/`mo review`) was retired in favor of
`mo diff` and code-first non-vacuous `promise` blocks.
