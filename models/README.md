# Model checks

Run `bash ci/check.sh models`. Java and the TLA+ tools v1.7.4 jar (TLC 2.19) are required.
Download `https://github.com/tlaplus/tlaplus/releases/download/v1.7.4/tla2tools.jar`
to `build/models/tla2tools.jar`, or set `TLA2TOOLS_JAR`. The runner verifies SHA-256
`936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88` before execution.
v1.7.4 is the newest stable release; the `v1.8.0` and `rolling` assets are rebuilt over time,
so no digest of theirs stays downloadable.
Missing tools are a local skip and fail under `CI=1`; a skip is not evidence.
Logs and generated counterexample traces remain under `build/models/`.

## Export generation checks

The finite instance has one kind, three generation IDs, three sequence/state values,
two-byte artifacts and at most two restarts. IDs represent collision-free random
identities; TLC does not prove operating-system entropy quality. A fetch starts with
its first pin and requests successive pages. Replace and restart preserve that fetch's
stale identity. Expiry/release are abstract actions, not a proof of clock sampling.
`NoMixedGeneration` checks both identity and byte provenance for every accepted page.
`NoReleasedRead` checks a history bit so a later release cannot hide a forbidden read.

The progress instance disables replacement, expiry and restart. It assumes weak fairness
of creation, reading and acceptance; `Completes` requires eventual acceptance. Commits
remain enabled. The general safety instance makes no unconditional progress claim.
Two negative configurations must produce invariant violations: sequence-based identity
must violate `NoMixedGeneration`, and bypassed release must violate `NoReleasedRead`.
These checks do not prove the Rust implementation, transport delivery, or output publication.

| Model action | Implementation and regression |
| --- | --- |
| CreatePin / Replace | `build_export_view` (`crates/mo-service/src/protocol/server.rs`) and `create_export_pin` (`crates/mo-service/src/binary/export.rs`); tested in `crates/mo-service` and `ci/check_export.py` |
| Commit | `Store::append` (`crates/mo-service/src/store/mod.rs`); old pinned artifact remains immutable after subsequent commits (`ci/check_export.py`, `ci/check_fetch.py`) |
| ReadPage | Generation ID comparison before `export_page_bounds` (`crates/mo-service/src/binary/export.rs`) and page copying with fixed offsets and counts |
| Expire | `ExportPin::is_expired` (`crates/mo-service/src/binary/export.rs`) checked on poll deadline and page requests |
| Restart | Process restart clears volatile export pins and starts empty; stale-ID page reads are refused (`ci/check_export.py`) |
| FetchAccept / final release | `ExportAccumulator::accept` (`crates/mo-service/src/binary/export.rs`) and atomic mode-`0600` publication in `write_export_atomic_0600` (`crates/mo-service/src/fetch.rs`) |

Development failure retained: the first release-negative-control run exposed an
unparenthesized TLA disjunction in the history-bit assignment, leaving a successor
variable unspecified. The runner rejected that error instead of treating any nonzero
exit as a detected invariant. Parenthesizing the expression yields the required
`NoReleasedRead` counterexample. The initial trace is retained in the local build logs.

## Failure capture checks

`Capture.tla` models one service's failure capture beside its application work. The finite
instance has three kinds, at most four failures, a three-record retention cap and at most two
successful updates. TLC explores about 108,000 distinct states in a few seconds.

- `Apply` and `Snapshot` are the only actions that change application state or the log
  position, and they run only between captures. `Fail` records both values, so
  `RecoveryUntouched` fails if any capture action changes them.
- `Retain`, `Evict` and `RetainRefuse` apply `Store::capture_failure` (`crates/mo-service/src/store/failures.rs`) retention to the record
  count. A repeat deletes only its own kind's previous latest. If that leaves no room, the
  repeat is refused and no other kind loses a record. A new kind that finds the store full
  evicts the kind whose latest record is oldest, first and latest together.
  `Retention` checks the cap and the one-first, at-most-two shape of each kind;
  `RepeatKeepsOthers` checks that a repeat never deletes another kind's record.
- `Commit` writes both halves and the evictions at once and publishes the id.
  `CommitUncertain` is a `COMMIT` that reports an error: the transaction may or may not be
  durable, no id is published, and the service stops. `Reopen` restarts a stopped service, so a
  later view can list a pair whose id was never published. `RollbackFail` also stops the
  service. `Rollback` is a clean refusal. `Crash` may happen while writing, committing or
  before counting. `PairComplete` checks that every published or retained id has both halves.
- `CountedOnce` checks one supervisor count per failure whatever the capture outcome, and
  `NoUnsafeContinue` checks that an uncertain store never returns to idle without a restart.

The byte cap (64 MiB) is not modeled; only the record-count cap is. SQLite atomic commit is a
modeling assumption, checked separately at process-kill boundaries in `crates/mo-service` store
tests and `ci/check_kill_loop.py`; this is not a power-loss proof.

Each invariant has a negative control, selected by the `Bug` constant, that must produce its
named counterexample:

| Configuration | `Bug` | Mutation | Invariant violated |
| --- | --- | --- | --- |
| `CaptureBadPublish.cfg` | `publish` | `Write` publishes the id before commit | `PairComplete` |
| `CaptureBadCount.cfg` | `count` | `Rollback` counts the failure a second time | `CountedOnce` |
| `CaptureBadRecovery.cfg` | `recovery` | `Commit` also advances the recovery log | `RecoveryUntouched` |
| `CaptureBadUnsafe.cfg` | `unsafe` | `Count` returns to idle after an uncertain outcome | `NoUnsafeContinue` |
| `CaptureBadRetention.cfg` | `bound` | A new kind is inserted without eviction | `Retention` |
| `CaptureBadRepeat.cfg` | `repeat` | A repeat with no room evicts another kind | `RepeatKeepsOthers` |

Development failure retained: the first run of the strengthened model found a crash after
`CommitUncertain` reaching `recover` with an unsafe handle, which the first `NoUnsafeContinue`
rejected. A crashed process is no longer running, so `recover` joins `count` and `stopped` as
an allowed phase; `Recover` keeps the handle unsafe, so the service still stops. Temporary
reachability invariants confirmed that `RetainRefuse`, `Evict` and an unpublished pair after
`CommitUncertain` are each reached in the passing configuration.

## Live upgrade swap checks

`Swap.tla` models one service process swapping its whole program while clients call it. The
finite instance has three programs, three client messages, each submitted once, and at most
two activations. Message 2 calls a tool that program 2 removes and program 3 restores. Crashes,
restarts and snapshots are unbounded; none of them grows the state. TLC explores about 29,000
distinct states, depth 20, in about a second.

The review door is the `Door` constant. With it off, every staged candidate activates and no
push names a migration, which is the model as it stood before the door; `Swap.cfg` and the
first three negative controls run that way. `SwapDoor.cfg` turns it on with message 2 alone
and at most two approvals: each push may name a migration, program 2 edits approved item `q`
into `q2` on the same owner, and program 3 keeps it and adds `r` on a new owner, which a yes
leaves unapproved. TLC explores about 102,000 distinct
states, depth 21, in about three seconds. The door with all three messages explores about 7 million
states and is not a configuration; the door touches messages only through the boundary, which
message 2 alone exercises.

The durable store is the program row (`prog`, `ord`), the append-only upgrade table, the
snapshot with its key and the log tail, where each record carries the key of the program that
appended it. `History` is what a restart replays: the snapshot followed by the tail. Everything
else (mailbox, upload slot, staged candidate, unsent replies) is volatile and lost on a crash.
The live boundary, re-admission and removed-tool replies are implemented in `crates/mo-service/src/service_loop/swap.rs`,
`crates/mo-service/src/store/programs.rs`, and `crates/mo-service/src/upgrade/commands.rs`.

| Model action | Implementation and regression |
| --- | --- |
| Submit | a tool call enters the service's FIFO mailbox |
| Handle | the live program's handler, then `Store::append` (`crates/mo-service/src/store/mod.rs`) of one record under its key; the reply waits for that commit |
| HandleRemoved | `tool removed by upgrade` reply after commit, no record, no effect |
| Reply | the acknowledgement for a committed record |
| Snapshot | `Store::snapshot` (`crates/mo-service/src/store/mod.rs`): the snapshot replaces the old one and clears the tail |
| Open / Stage / StageRefuse | an upload slot opens only on the active base; pages arrive (`crates/mo-service/src/binary/upload.rs`); the last page stages a compiled candidate or refuses |
| CommitRequest | commit names the base again and is checked against the active program |
| Committed / Refused / Uncertain | `Store::activate` (`crates/mo-service/src/store/programs.rs`), returning `ActivationStatus::{Activated, Refused, Unsafe}` with confirmed rollback on refusal; enabled only at a message boundary (`prepare_swap`/`finish_swap` in `crates/mo-service/src/service_loop/swap.rs`) |
| Crash / Restart | restart reads the program row (`Store::read_program`), restores the snapshot and replays the tail with that program; `run_push` (`crates/mo-service/src/upgrade/commands.rs`) reports `candidate source is already active` and never reruns a migration |
| Decide | the decision on the event loop after the checks pass: activate under `intent` when every approved item is kept and no migration is named, otherwise store the pending upgrade under its review id and release the slot |
| Yes / Recheck / RecheckRefuse / No | Robert's answer names a review id; only an exact match rechecks the stored bundle; a failed recheck or a no drops the pending upgrade |
| Approve / Setting | a first approval writes `approvals`, raises the approval-set version and makes the pending upgrade stale; a change of setting leaves a held upgrade held |
| Stale | the base or the approval-set version moved between the decision and the boundary: nothing activates |

A push of the active candidate, or of a stale base, is answered without changing anything, so
those pushes are stuttering steps; the base guard on `Open` and `CommitRequest` is what stops
a re-push after a crash from rerunning a migration. Committed leaves the mailbox unchanged:
queued messages are re-admitted in their original order ahead of later arrivals, and a queued
call to a removed tool reaches `HandleRemoved` under the new program.

- `SingleAuthority`: a serving process runs the program in the durable row, an uncertain commit
  leaves nothing serving until restart, and the row's ordinal names the last upgrade record.
  Because `Handle` appends under the live program, this also means every message is handled by
  the program that is durable at that moment.
- `MessageConservation`: no message appears twice in `History`, every acknowledged message
  appears exactly once, and a message answered `tool removed by upgrade` never appears.
- `NoCrossUpgradeRecord`: the snapshot and every tail record carry the durable program's key,
  so replay never applies a record under a program other than the one that appended it.
- `NoUnreviewedIntent`: an activation without a person keeps every approved item and names no
  migration, judged against the approvals at the moment it commits.
- `YesNamesCandidate`: an activation after a yes binds exactly the review id that yes named:
  the base it replaced, the candidate, the migration and the approval-set version it committed
  under.

Each invariant has a negative control, selected by the `Bug` constant, that must produce its
named counterexample:

| Configuration | `Bug` | Mutation | Invariant violated |
| --- | --- | --- | --- |
| `SwapBadAuthority.cfg` | `authority` | the old program keeps serving after an uncertain commit | `SingleAuthority` |
| `SwapBadConservation.cfg` | `conservation` | removed-tool replies are sent before the outcome is known; a refusal leaves the queue intact and the old program applies the answered call | `MessageConservation` |
| `SwapBadCrossRecord.cfg` | `cross` | the activation keeps the old snapshot and tail, only rewriting the key | `NoCrossUpgradeRecord` |
| `SwapBadVersion.cfg` | `version` | the commit checks the base but not the approval-set version | `NoUnreviewedIntent` |
| `SwapBadReview.cfg` | `rid` | a yes matches the pending upgrade on its candidate alone | `YesNamesCandidate` |

These checks do not prove the Rust code, SQLite durability or atomic commit (an assumption, as in
the capture model), behaviour on power loss, or any wall-clock budget for the boundary or the
transaction. Client retries are not modeled: a message lost with the mailbox is never
resubmitted, so at-least-once delivery from clients is outside this model. Migration contents are
abstract: the model checks which messages the migrated state covers, not its values.

Development failure retained: the first cross-record control kept the tail but still wrote the
snapshot at the head, so replay applied the tail twice, and TLC reported `MessageConservation`
before `NoCrossUpgradeRecord`. The control now keeps the old snapshot and tail together, which
breaks only the key. Temporary reachability invariants confirmed that the passing configuration
reaches a second activation, a removed-tool reply under program 2, a call to the restored tool
appended under program 3, an uncertain commit both durable and not, a re-admitted queue after
commit, and a crash with an applied but unacknowledged message.

Finding from the door's model: a decision under `intent` reads the approvals before the
boundary, and Robert can approve an item in between. If the commit checks only the base, a
candidate that drops the newly approved item activates without him (`SwapBadVersion.cfg`). The
activation transaction therefore checks the approval-set version as well as the base, on the
unattended path as on the path after a yes. Temporary reachability invariants confirmed that
`SwapDoor.cfg` reaches an unattended activation, one after an approval, a yes on an edited
item and on a migration, two yes activations in one run, a removed-tool reply after a yes, a
stale commit on each path, a recheck, a held push replacing a pending upgrade while another
candidate is staged, a pending upgrade surviving a crash, an edited item approved by a yes, and
an item added on a new owner left unapproved after a yes.

## Process scheduler checks

`ProcessScheduler.tla` models Mo's isolated-heap process scheduler (`crates/mo-vm/src/scheduler/`)
and pure-Mo supervision loop (`lib/supervisor.mo`). The finite instance models a `OneForAll`
supervisor (`s`), a caller (`c`), and two supervised workers (`w1` and `w2`, with `w2` also acting
as a second concurrent sender to `w1`) with bounded mailbox capacity `Cap = 2`, per-sender sequence
bound `MaxSeq = 2`, and supervisor restart budget `MaxRestarts = 2`.

- `MailboxBounds`: worker and caller reply mailboxes never exceed their configured data capacity,
  and a closed caller reply mailbox holds no buffered entries.
- `PerSenderFifo`: legal cross-sender reordering preserves strict per-sender FIFO order for data
  messages and delivers a worker's reply before its `Down` signal on `Process.ask`.
- `MonitorLinkDelivery`: dead workers hold no lingering links or active monitors, and every active
  monitor on an exiting worker (or newly registered on an already-dead worker) delivers `Down`.
- `CallerMailboxCleanup`: closing or dropping a caller's one-shot reply mailbox detaches attached
  monitors and clears its buffer.
- `NoLostWakeups`: no `send_wait` sender remains parked on a dead worker or on a mailbox with free
  capacity.
- `RestartIntensityBounded`: a live supervisor never exceeds `MaxRestarts` and terminates cleanly
  (both on restart-intensity exhaustion and on external `SupShutdown`) with no surviving or linked
  children (`w1`, `w2`), even when dual `Down` and `Exit` signals from simultaneous sibling crashes
  interleave in `supQ`.

Each invariant has a negative control selected by `Bug`:

| Configuration | `Bug` | Mutation | Invariant violated |
| --- | --- | --- | --- |
| `ProcessSchedulerBadBound.cfg` | `bound` | `SendW1` enqueues past `Cap` | `MailboxBounds` |
| `ProcessSchedulerBadFifo.cfg` | `fifo` | `RecvW1`/`RecvAsk` pop without per-origin eligibility | `PerSenderFifo` |
| `ProcessSchedulerBadMonitor.cfg` | `monitor` | `ExitW1` clears active monitor without enqueueing `Down` | `MonitorLinkDelivery` |
| `ProcessSchedulerBadClose.cfg` | `close` | `CloseAsk` closes reply mailbox without detaching monitor | `CallerMailboxCleanup` |
| `ProcessSchedulerBadWakeup.cfg` | `wakeup` | `ExitW1` leaves `send_wait` senders parked on dead worker | `NoLostWakeups` |
| `ProcessSchedulerBadRestart.cfg` | `restart` | `SupHandleSignal` restarts past `MaxRestarts` | `RestartIntensityBounded` |

Development failure retained: the initial draft did not bind `askGen` to the monitored worker
generation, allowing a freshly restarted worker to send a reply on an earlier generation's open
reply mailbox after `Down` had already been consumed. Modeling dual `Down` plus `Exit` signals and
retired worker generations across `w1` and `w2` exhaustively checks 204,084 distinct states.
