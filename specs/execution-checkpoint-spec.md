# Execution checkpoints — Draft 0.1

A checkpoint accelerates reconstruction of one committed run. The
[journal](execution-journal-spec.md) and the authority's committed references
determine the accepted history. A checkpoint is neither a new graph decision nor
an ownership grant. Its sequence MUST be the end of a published batch.

## Representation

Use the [journal grammar](execution-journal.cddl) types and deterministic CBOR
rules. The following additional rules describe complete, individually encoded
objects. Each `digest` names the exact encoded bytes of the referenced object
within the same storage namespace.

```cddl
checkpoint = ["htlk.checkpoint", "0.1", namespace: tstr, run: tstr,
              through: positive, segment: digest, header, first: digest, chunks: positive]
header = [fingerprint: digest, root: digest, status: "running" / terminal,
          owner: tstr / null, fence: millis, expires: millis / null,
          last-time: millis, eligible: millis]
chunk = ["htlk.chunk", "0.1", namespace: tstr, run: tstr, through: positive,
         ordinal: positive, next: digest / null, [+ item]]
item = ["record", family, id: tstr, revision: positive, final: bool, payload: bstr]
     / ["command", id: tstr, request: digest, sequence: positive]
     / ["start", principal: tstr, method: tstr, target: digest, key: tstr,
        request: digest, expires: millis]
     / ["origin", fingerprint: digest, envelope: digest]
     / ["dependency", domain: tstr, identity: tstr, object: digest]
```

`segment` covers `through`; the batch at that sequence is included, later
batches are not. `header` captures the exact active graph and scope, lifecycle,
owner, fence (nonnegative counter), lease expiry, committed time and eligibility.
Owner and expiry are either both present or both absent. An inactive owner
retains the last fence. The original start receipt, when present, identifies
the original graph even after extension. It is not a live lookup of that key.

Chunk order is newest page first: the root `first` names ordinal `chunks`, and
`next` names the preceding ordinal down to one, whose link is null. Writers can
therefore stream pages with only a prior digest and one pending page in memory.
Each item occurs once. Process pages in ascending ordinal for canonical export:
record family and UTF-8 ID order, command ID order, optional start, origins in
fingerprint order, then dependencies in domain/identity order. No item splits
across pages. Readers can verify descending order using the inverse comparison
between adjacent pages. Reject gaps, duplicates, wrong namespace, run or sequence,
invalid links and excess lengths before exposing reconstructed state.

Record payloads are canonical CBOR bytes of complete validated checkpoints,
including manifests, waits, timers, usage, attempts, observations and tombstones.
Include every required executable origin. The closed dependency domains are
`artifact`, `provenance`, `mcp` and `late`; preserve producer links and all
applicable labels. The artifact dependency names the storage digest, not a
new identity. Omit expired bytes; retaining historical metadata never prevents
later expiry. Preserve owner-scoped evidence as separately versioned dependencies;
never substitute a newer MCP session for a historical one.

## Publication and restoration

1. Capture an immutable view at an accepted generation. Bound retained state,
   page size, outstanding uploads and elapsed work independently. Apply
   backpressure or abort if the view cannot be retained.
2. Stream complete pages and verify dependencies. Publish the root last, then
   attach its reference to the matching history. Concurrent progress cannot
   move the checkpoint's sequence or roll back the current head. Interrupted
   uploads are ineligible for restoration.
3. Restore only a checkpoint reachable from the selected history. Verify the
   root, pages, record revisions, receipts and exact origins against trusted
   committed references. Replay the contiguous suffix to the committed head.
   An older checkpoint is usable only with a complete verified suffix.
4. For execution, acquire fresh authority, re-admit executable origins, verify
   protected artifacts, reconcile current receipts, external work and shared
   accounting, and rebuild derived indexes. Do not renew deadlines or reset
   usage. Reject incompatible code and unreconciled evidence. Read-only queries
   do not acquire authority or execute recovery work.

Transport handles, sockets, task state in memory, credentials, function pointers,
cached grants and scheduling queues are never checkpoint fields. Suspension
requires confirmed publication and an explicit fenced handoff before resuming
elsewhere. A copied checkpoint cannot establish that the source has stopped.

For an explicit handoff, atomically publish an `ownership_parked` event with
eligibility `9223372036854775807`, a checkpoint through that event, and a
binding from `["htlk.suspension/0.1", run-key-digest, generation]` to its
manifest digest. An ordinary park at the same time has no such binding.
While bound, reject ordinary discovery and early command wakes. Resume only
by comparing the exact suspended manifest at the same authority and acquiring
a new fence. Never transfer a live lease, reset usage or extend graph deadlines.
