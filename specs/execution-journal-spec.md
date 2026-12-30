# Portable execution journal — Draft 0.1

This specifies immutable **run** history for portable execution stores. It does
not define the database's own write-ahead log. See the
[runtime rules](runtime-spec.md#14-persistence-and-crash-recovery) for acceptance.
The [grammar](execution-journal.cddl) describes one segment. All arrays have
fixed field order. Use the [HTLK deterministic CBOR profile](../crates/htlk-executable/src/cbor/README.md#htlk-01-encoding-profile)
for the outer value and every embedded CBOR byte string. Reject trailing bytes,
alternate versions, unknown discriminators, arithmetic overflow and noncanonical
data. Count each layer against finite decoding and retained-byte budgets.

## Segments and batches

One segment belongs to one persistent namespace and opaque run ID. Its predecessor
is null exactly at sequence 1, otherwise the SHA-256 digest of the exact previous
segment bytes, formatted as `sha256:` and 64 lowercase hexadecimal digits. Check
that the predecessor belongs to the same stream and ends immediately before this
segment. All counters fit signed 64-bit integers. Times are nonnegative milliseconds.

Each nonempty batch covers exactly the events for this run in one physical
publication. Preserve original batch boundaries on export; never split a batch
between segments. A segment may group complete batches. The batch ID identifies
the publication within its namespace; a compound update uses the same ID for
every participant. The authority binds that ID to the actual commit position.
Preparing a segment neither assigns that position nor publishes it. Only the
last sequence in each batch can be a snapshot boundary. Segment and batch
first/last values are inclusive and MUST agree with the entries. Sequences start
at 1, advance by exactly one and never wrap. Time cannot decrease within a run.

## Event semantics

An entry inherits its run ID. Its last field contains the exact canonical
encoding of one payload chosen by the event kind:

| Kind | Payload rule | Acceptance |
| --- | --- | --- |
| `run_created` | `creation` | First event only, no command, unowned root |
| `run_initialized` | `initialization` | Pristine run; bind initial records and the authenticated start receipt |
| `ownership_acquired` | `lease` | Unowned or expired, next fence, actor is owner |
| `ownership_renewed` | `lease` | Current unexpired owner and fence, expiry cannot decrease |
| `ownership_parked` | `lease` | Live owner releases authority; last field is the next eligible time |
| `records_committed` | `decision` | Live owner and fence; unique command, checked writes and optional root/status |
| `terminal_receipt` | `body` | Terminal only; one new final reply, no status or root changes |
| `artifact_expired` | `body` | Terminal only; one new final tombstone with source protection |

The lease interval excludes its expiry. A new lease expires after the event
time; a park time may equal it. Ownership events have no command. The start
receipt fields are principal, method, original fingerprint, key, request digest
and expiry; the actor and key match the event. A committed command retains its
original actor, causation, run ID and body for digest reconciliation.

Writes are complete replacement records sorted first by the **declaration
order** of `family` in the grammar and then by exact UTF-8 record ID. Reject
duplicates. A null previous revision inserts revision one; otherwise require
an exact nonfinal prior revision and increment it. Validate the closed record
schema for the selected runtime implementation before using a record. A null
status/root preserves the prior value; a non-null expected fingerprint must
match the active graph. Validate the entire proposal before exposing any write.

## Replay

Start at creation or a verified committed checkpoint. Check the complete suffix,
including attribution, bounds, revisions, fences, status and producer identities.
Reject truncation against the selected manifest upper bound. Discard partial
reconstruction on error. Replay performs no provider operations, policy decisions
on behalf of the original actor, receipt acknowledgments or authority acquisition.
Raw journal data is protected content. Internal receipt indexes and delivery bits
are not portable entry fields.

The [creation vector](examples/execution-journal.json) shows the decoded event
payload in the final entry field. Encode that array first and insert its bytes
as a CBOR byte string before hashing the complete segment. Each negative case
replaces the element at a zero-based index path in the decoded example.
