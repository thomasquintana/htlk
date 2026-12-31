# Portable execution storage — Draft 0.1

The portable profile separates immutable execution data from the transactional
authority that accepts it. This contract applies to implementations offering
portable storage. A legacy database schema is not a portable object format.

## Objects

An object reference is the [journal grammar](execution-journal.cddl) `digest`
of the complete canonical bytes, resolved within the authority's persistent
namespace. It does not encode a credential, URL or path. Distinguish the digest
of stored bytes from the executable fingerprint, typed value digest and artifact
ID. Never compare an object provider's entity tag as a content digest. Check
expected length, digest, type, canonical encoding and logical identity before
use. Reject malformed or unsupported objects; never silently treat one as absent.

For a hierarchical provider the portable layout is
`<namespace>/objects/<first-two-hex>/<64-lowercase-hex>`, using the digest
without its `sha256:` prefix. Namespace components consist of one or more
ASCII letters, digits, hyphens or underscores, at most 128 bytes. All graph
and record identifiers remain opaque payload fields. An adapter may translate
physical keys bijectively. Never traverse links outside a host-owned root.

Require immutable create or exact-byte reuse, bounded reads, length lookup and
reclamation. A completed durable write must survive the provider's stated failure
model. Filesystem publication requires durable file contents and directory
entries, with no partial visibility. A memory store is ephemeral. Range, list,
multipart and conditional write support are optional. Fallbacks obey the same
byte and access limits; no listing is authoritative. Untrusted bytes cannot be
served on the strength of a matching key alone.

A provider may group media flushes for prepared immutable dependencies. For
separate stores, finish the durability barrier for all such writes, including
reused bytes and inventory pages, before attempting the authority transaction.
Only the [paired local log](#paired-local-log) may commit dependencies and
authority together. Failed or interrupted flushes grant no publication rights.
Standalone writes remain individually durable.

## Manifests and indexes

Use the [journal](execution-journal-spec.md) encoding profile and types:

```cddl
manifest = ["htlk.manifest", "0.1", namespace: tstr, run: tstr,
            generation: positive, previous: digest / null,
            fingerprint: digest, root: digest, status: "running" / terminal,
            timestamp: millis, through: positive, segment: digest,
            checkpoint: digest / null, index: digest]
index = ["htlk.index", "0.1", namespace: tstr, run: tstr, level: millis, [+ slot]]
slot = [key: bstr, target: digest]
```

An initial generation is one with null predecessor. Later generations increment
by one and name the previous accepted manifest. `through` is the final committed
sequence in `segment`. The optional [checkpoint](execution-checkpoint-spec.md)
must belong to the same history and end no later than `through`. Header claims
must agree with the selected journal. A generation is not a store-wide position.

The index is a bounded tree. Slots are strictly increasing by raw unsigned byte
order. Internal keys are inclusive child maxima, with disjoint child ranges,
same stream and level exactly one lower. At level zero, keys are canonical CBOR
arrays encoded as bytes:

| Key | Target |
| --- | --- |
| `["journal", last_sequence]` | Segment with that last sequence |
| `["checkpoint", through]` | Complete checkpoint root |
| `["record", family, id, revision]` | Page or segment containing this record version |
| `["artifact", artifact_id]` | Accepted metadata, never a grant to read value bytes |
| `["origin", fingerprint]` | Original executable envelope |
| `["evidence", domain, identity]` | Exact provenance, late or owner-scoped evidence object |

Positive numeric fields use signed 64-bit bounds. The remaining key components
are text. Index traversal checks the selected target and bounds depth, fan-out,
pages, bytes and work. Update only affected paths. Preserve historical roots.
An invalid index cannot establish an accepted record or authorize a dispatch.

## Commit protocol

One transactional authority owns each partition. Route the entire atomic workload,
including cross-run references, retries and compound MCP accounting, to that
authority. Separate authorities have no common committed position. The local
profile requires exclusive ownership of its durable root; shared execution
requires transactional fencing across independent processes.

1. Read the committed heads, owner generations, revisions and relevant facts.
   Reserve staging protection against collection. Prepare a bounded proposal
   with a stable request identity. Verify canonical data, complete output
   inventory, applicability to the observed state and all domain rules.
2. Store immutable dependencies first, including artifact bytes, journal batches
   and index pages. Write manifests last. Unreferenced uploads are not observable
   execution decisions. No mutable-state transaction spans network uploads.
3. Inside one atomic acceptance operation independently validate the proposal
   against authoritative facts and the exact verified objects. Recheck owner,
   fence, expiry, time watermark, processing grant, deadlines, active root,
   generation, expected revisions, finality, receipts, quota and reservation
   changes, source retention and producer uniqueness. A raced assumption or
   invalid timestamp requires rejection and fresh preparation.
4. Publish all participants' heads, required receipt identities, reservation and
   reference changes, committed time and recoverable notifications together.
   Journaled inspection-domain facts share one new store position and a mapping
   to their terminal sequences. Preserve ordinal and change ordering; other
   commits do not advance this position. Only then release staging protection.
5. On definite rejection discard the proposal. On uncertain acknowledgment
   stop effectful progress and reconcile the original identity from a healthy
   authority. A missing response does not establish rollback. Never retry an
   external effect as part of storage reconciliation.

Readers pin a committed position, then resolve immutable objects. Retain
authority-backed evidence of the current head, bindings, routing, ownership,
receipt lifetimes and consumer offsets across restarts. The optional catalog
is a separate, rebuildable summary with independent progress; it receives no
serialized context, journal payload, value or protected response. Catalog lag
cannot alter an authoritative query or authorize work.

The logical outbox delivers one hint per committed `(run, sequence)`, including
every decision inside an atomic publication. Acknowledge these hints durably,
idempotently and in arbitrary order. A contiguous physical cursor may skip a
publication only after all its run hints have been acknowledged. Keep both
forms of progress disjoint from application consumer offsets. Neither changes
the inspection position, emits a notification or grants execution rights.

### Paired local log

When local batching is enabled, a store-wide supervisor may reserve a free
coordinator slot for a new relative-time start. The reservation conveys no
authority. A successful creation batch may append `ownership_acquired` at
sequence three, after `run_created` and `run_initialized`. Validate the first
fence, owner, timestamp, expiry and start binding together. The entire batch
has one inspection position. Deliver the lease only after durable confirmation;
duplicates return the original run without delivering another lease. On a lost
handoff, normal expiry and higher-fence recovery apply. Attached-only engines
never reserve a slot on admission.

The confirmed lease may carry already-encoded inline inputs from that start
to the first private draft. Charge metadata, bytes and bookkeeping against at
most half the draft budget. Drop the handoff on a changed sequence or fence.
Check live authority before reuse, and authorize and verify each value only
when selected. Aliases and cache misses retain the cold-read barrier.

One exclusive Unix owner may pair its object directory with a segmented
transaction log. A distinct `htlk.logged/0.1` HEAD selects a hash-linked
prefix. Each serial has a four-byte big-endian descriptor length, a
deterministic CBOR descriptor and one deterministic CBOR tail:

```cddl
descriptor = ["htlk.local/0.1", control: bstr, redo: digest / null]
tail = ["htlk.redo/0.1", [+ bstr]] / ["htlk.materialized/0.1", digest / null]
```

`control` is the ordinary authority record. Hash the descriptor for the
predecessor link and HEAD. A nonempty redo tail contains exact object bodies
in strictly increasing digest order. Its digest must equal `redo`. A bounded
group may put all pending bodies in its first record. Extra unreferenced
bodies confer no rights. Never split a group across HEAD updates. An empty
record uses the materialized form with null. The materialized form repeats
the descriptor's redo digest; a missing or truncated tail is not this marker.

Keep pending and undrained bodies bounded. Spill excess writes durably before
publication. Prepare the complete log prefix, order file and directory writes
before replacing HEAD, then flush through stable media before exposing a
receipt or head. Reconcile uncertain replacement by reopening. Ignore files
beyond HEAD. Reads of pending or logged content still require exact digest
and length verification and the ordinary authority and access checks.

Materialization copies the immutable bytes to their ordinary addresses. Reuse
requires byte verification. Only after those files and directory entries are
durable may the writer atomically replace a segment with its unchanged
descriptor and materialized marker. Make the replacements durable before
deleting any object they could restore. Replay outstanding tails before
reopening for work. A crash during copying may repeat an immutable write;
it cannot repeat an execution decision or dispatch. Reject damaged committed
records, mismatched roots and attempts to open a paired log as a separate
authority. Neither the shared authority nor its notifications carry redo bytes.

## Expiry and collection

Commit tombstones under the same authority as new references. Check the
producing run, active references, audit promises and shared consumers. Historical
metadata survives expiry but cannot revive content. Protect in-flight reads
through their selection boundary. Before deleting unreachable bytes, exclude
pending publications, retained history and shared live references. Reserve
deletion against concurrent reuse until completion or reconciliation. Reclaim
abandoned staging only after its authority is definitively retired. A timer,
cache eviction, object listing or historical reference alone is insufficient.

The generation-fenced profile binds an opaque inventory root to each accepted
publication in the same transaction. Pages are canonical CBOR:

```cddl
inventory = ["htlk.inventory/0.1", namespace: tstr, request: digest,
             semantics: digest, previous: digest / null, [1*128 digest]]
deletion = ["htlk.delete/0.1", namespace: tstr, [1*1000 digest]]
```

Inventory pages contain the sorted, distinct addresses of newly bound historical
dependencies, including exact-byte reuse. Split ascending addresses into groups
of 128, newest page last, with at most 2048 pages. Preserve these pages and
their contents for retained history. Independently retain live artifact bytes
and current checkpoint roots and chunks. A superseded checkpoint binding records
its historical identity; it need not keep redundant recovery bytes. Standalone
exports without a committed binding are staging. Coordinate their transfer with
collection or use an attached checkpoint.

Preparation pins the deletion generation before relying on staged objects,
excludes the reserved addresses and compares that generation at acceptance.
The collector compares both the generation and the full control serial of its
reachability scan before advancing the generation to reserve a sorted deletion
page. This retires every older preparation, including any unresolved attempt
which did not commit before the comparison. Never release on a timeout: after
interruption, drain outstanding provider deletes before reconciling the exact
reservation. Release advances the generation again. The deletion page digest
binds the reservation receipt. The corresponding notification holds the sorted
addresses in reusable numbered control slots; it does not create new candidate
objects. Only the active generation's notification grants exclusion.
