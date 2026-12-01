---
title: A WebSocket in mo serve is one socket with two handles, and the handles share their mode
date: 2026-12-01
category: architecture-patterns
module: crates/mo-service
problem_type: architecture_pattern
component: service_layer
severity: medium
applies_when:
  - Changing how the events broker in `sse_broker.rs` writes to, polls or closes a stream
  - Changing how the `mo serve` poller parks, queues or drops a connection
  - Giving a second thread its own handle to a connection another thread already uses
tags: [websocket, mo-serve, sse-broker, try-clone, nonblocking, worker-queue]
---

# A WebSocket in mo serve is one socket with two handles, and the handles share their mode

## Context

An accepted WebSocket in `mo serve` is used by two threads. A worker reads
frames from it, and the events broker thread (`mo-api-sse`) writes every frame
to it: the handshake, replies, published events, pings and the close frame. One
writer means frames never interleave. The broker gets its handle from
`TcpStream::try_clone`.

Two things went wrong or nearly went wrong while this was built (the work is on
branch `t3/phase3-api`, not merged when this was written).

## Guidance

**The two handles are one open file.** `try_clone` duplicates the descriptor,
and both descriptors share the blocking mode and the read and write timeouts.
`set_nonblocking` or `set_read_timeout` on one handle changes the other. The
worker switches its handle between blocking and nonblocking as it serves and
parks the connection, so the broker must not set the mode of a WebSocket
stream. If it does, a worker's read can fail with `WouldBlock` and close a
healthy socket, depending on which thread runs first. The broker therefore:

- does not call `set_nonblocking` on a WebSocket stream;
- sends with `MSG_DONTWAIT` (`SendFlags::DONTWAIT`), which makes that one call
  nonblocking whatever the mode is;
- does not poll a WebSocket stream for input and never reads from it, because
  the bytes belong to the worker.

**Each half must be able to end the other.** Dropping one handle does not close
the socket. The reading half holds an `Arc<()>` whose only other owner is the
broker; when the broker sees it is the last owner, the reader has gone, and the
broker sends what is queued and shuts the socket down. In the other direction
the broker calls `shutdown(Both)` on a WebSocket it gives up on, so the reader
sees end of file.

**An open WebSocket is not a new request.** The poller hands a readable
connection to the worker queue, which holds 64. For a new HTTP request a full
queue rightly means `503`. For an open WebSocket the first version did the same
thing: it wrote an HTTP `503` into the middle of the WebSocket stream and
dropped the socket. The poller now leaves a readable WebSocket parked until the
queue has room; its unread bytes wait in the kernel.

## Why This Matters

Neither fault shows with one client. The mode race depends on thread timing.
The queue fault needs more than 64 sockets readable at once: a run of 100
sockets sending 20 messages each closed 30 sockets and completed none, where
the fixed build completed all 100 in about 0.2 seconds. Single-socket tests and
the frame codec's unit tests passed throughout.

## When to Apply

- Before adding a `set_nonblocking`, a timeout or a read to the broker's driver
  loop, check whether the stream is a WebSocket.
- Before adding a path that drops a parked connection, check what it does to an
  open WebSocket.
- When a change touches either, run the 200-socket burst in
  `crates/mo-cli/tests/api_websocket_tests.rs`; it fails on the queue fault.
  Nothing tests the mode race, so that part is held only by this note.

## Examples

The broker's send flags and its registration of a new stream, in
`crates/mo-service/src/sse_broker.rs`:

```rust
SendFlags::NOSIGNAL.union(SendFlags::DONTWAIT)
```

```rust
if websocket.is_none() {
    let _ = stream.set_nonblocking(true);
}
```

The poller's guard, in `crates/mo-service/src/api_server.rs`:

```rust
Ok(_) if idle_conns[idx].websocket.is_some() && queue_full() => waiting = true,
```

## Related

- `docs/reference/README.md` section 11.6, the paragraph on `Api.websocket`.
